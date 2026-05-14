use crate::{
    audio::{to_mono_16k, RollingAudioBuffer},
    settings::Settings,
};
use anyhow::{anyhow, Context};
use base64::{engine::general_purpose, Engine as _};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};

#[derive(Debug, Clone)]
pub struct RealtimeTranscript {
    pub text: String,
    pub ttft_ms: Option<f64>,
    pub total_ms: Option<f64>,
}

pub type RawLogger = Arc<dyn Fn(&str, String) + Send + Sync>;
pub type CommitCallback = Arc<dyn Fn() + Send + Sync>;

/// Configures how a realtime session is end-pointed.
#[derive(Clone, Default)]
pub struct RealtimeOptions {
    /// When true, use ElevenLabs server-side VAD (`commit_strategy=auto`).
    /// When false (default), the session is in manual-commit mode and stops
    /// when `finish()` is called by the caller.
    pub server_vad: bool,
    /// Silence duration (ms) the server will wait before auto-committing the
    /// utterance. Only consulted when `server_vad` is true.
    pub server_vad_silence_ms: Option<u64>,
    /// Optional callback fired the first time the server emits a non-empty
    /// `committed_transcript` event — the canonical "end of utterance"
    /// signal in server-VAD mode.
    pub on_commit: Option<CommitCallback>,
}

pub struct RealtimeTranscription {
    stop_tx: Mutex<Option<oneshot::Sender<()>>>,
    done_rx: Mutex<Option<oneshot::Receiver<anyhow::Result<RealtimeTranscript>>>>,
}

impl RealtimeTranscription {
    pub fn start_with_logger(
        settings: Settings,
        buffer: Arc<RollingAudioBuffer>,
        started_at: Instant,
        on_partial: impl Fn(String) + Send + Sync + 'static,
        raw_logger: Option<RawLogger>,
    ) -> Arc<Self> {
        Self::start_with_options(
            settings,
            buffer,
            started_at,
            on_partial,
            raw_logger,
            RealtimeOptions::default(),
        )
    }

    pub fn start_with_options(
        settings: Settings,
        buffer: Arc<RollingAudioBuffer>,
        started_at: Instant,
        on_partial: impl Fn(String) + Send + Sync + 'static,
        raw_logger: Option<RawLogger>,
        options: RealtimeOptions,
    ) -> Arc<Self> {
        let (stop_tx, stop_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        let session = Arc::new(Self {
            stop_tx: Mutex::new(Some(stop_tx)),
            done_rx: Mutex::new(Some(done_rx)),
        });
        let partial = Arc::new(on_partial);
        tauri::async_runtime::spawn(async move {
            let result = run_realtime_session(
                settings, buffer, started_at, stop_rx, partial, raw_logger, options,
            )
            .await;
            let _ = done_tx.send(result);
        });
        session
    }

    pub async fn finish(&self) -> anyhow::Result<RealtimeTranscript> {
        if let Some(tx) = self.stop_tx.lock().take() {
            let _ = tx.send(());
        }
        let rx = self
            .done_rx
            .lock()
            .take()
            .ok_or_else(|| anyhow!("realtime transcription already finished"))?;
        timeout(Duration::from_secs(12), rx)
            .await
            .context("timed out waiting for realtime transcript")?
            .map_err(|_| anyhow!("realtime transcription task was cancelled"))?
    }
}

async fn run_realtime_session(
    settings: Settings,
    buffer: Arc<RollingAudioBuffer>,
    started_at: Instant,
    mut stop_rx: oneshot::Receiver<()>,
    on_partial: Arc<dyn Fn(String) + Send + Sync>,
    raw_logger: Option<RawLogger>,
    options: RealtimeOptions,
) -> anyhow::Result<RealtimeTranscript> {
    let request_started = Instant::now();
    let token = fetch_token(&settings).await?;
    let ws_url = scribe_ws_url(&settings, &token, &options);
    let (mut ws, _) = connect_async(ws_url).await.context("failed to connect to ElevenLabs")?;
    let mut last_sent = started_at;
    let mut interval = tokio::time::interval(Duration::from_millis(settings.audio_chunk_ms.max(100)));
    let mut state = TranscriptState::default();
    let mut first_chunk = true;

    loop {
        tokio::select! {
            _ = interval.tick() => {
                let now = Instant::now();
                let sent = send_audio_chunk(&mut ws, &buffer, last_sent, now, false, first_chunk).await?;
                if sent {
                    first_chunk = false;
                }
                last_sent = now;
            }
            _ = &mut stop_rx => {
                let now = Instant::now();
                let _ = send_audio_chunk(&mut ws, &buffer, last_sent, now, true, first_chunk).await?;
                break;
            }
            msg = ws.next() => {
                handle_message(msg, &on_partial, &mut state, request_started, raw_logger.as_ref(), options.on_commit.as_ref())?;
            }
        }
    }

    let commit_deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(commit_deadline);
    loop {
        tokio::select! {
            _ = &mut commit_deadline => break,
            msg = ws.next() => {
                handle_message(msg, &on_partial, &mut state, request_started, raw_logger.as_ref(), options.on_commit.as_ref())?;
                if !state.final_text.trim().is_empty() {
                    break;
                }
            }
        }
    }
    let _ = ws.close(None).await;
    let mut text = if state.final_text.trim().is_empty() {
        state.partial_text
    } else {
        state.final_text
    };
    // Strip trailing single-character noise like ".D" or stray letters/digits that
    // sometimes get appended after the real utterance. These are typically isolated
    // single-glyph tokens with no surrounding space/punctuation context. We keep the
    // raw form in raw_logger output for debugging.
    let cleaned = strip_trailing_single_char_fragment(&text);
    if cleaned.len() != text.len() {
        if let Some(logger) = raw_logger.as_ref() {
            logger(
                "info",
                format!(
                    "stripped trailing single-char fragment: {:?} -> {:?}",
                    text, cleaned
                ),
            );
        }
        text = cleaned;
    }
    Ok(RealtimeTranscript {
        text: text.trim().to_string(),
        ttft_ms: state.ttft_ms,
        total_ms: Some(request_started.elapsed().as_secs_f64() * 1000.0),
    })
}

#[derive(Default)]
struct TranscriptState {
    /// The most recent in-progress (uncommitted) transcript.
    partial_text: String,
    /// Accumulated committed transcript. ElevenLabs may emit `committed_transcript`
    /// either cumulatively (each new commit is a strict superset of the previous one)
    /// or incrementally (each new commit is a small new chunk). We auto-detect.
    final_text: String,
    ttft_ms: Option<f64>,
}

fn handle_message(
    msg: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    on_partial: &Arc<dyn Fn(String) + Send + Sync>,
    state: &mut TranscriptState,
    started: Instant,
    raw_logger: Option<&RawLogger>,
    on_commit: Option<&CommitCallback>,
) -> anyhow::Result<()> {
    let Some(msg) = msg else {
        return Err(anyhow!("ElevenLabs websocket closed"));
    };
    let msg = msg?;
    if !msg.is_text() {
        return Ok(());
    }
    let raw = msg.to_text()?.to_string();
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            if let Some(logger) = raw_logger {
                logger("warn", format!("non-JSON realtime message: {raw} ({err})"));
            }
            return Ok(());
        }
    };
    let message_type = value["message_type"]
        .as_str()
        .or_else(|| value["type"].as_str())
        .unwrap_or_default();
    // Pull text from a few candidate fields the API has used across versions.
    let text_field = value["text"]
        .as_str()
        .or_else(|| value["transcript"].as_str())
        .or_else(|| value["delta"].as_str());

    if let Some(logger) = raw_logger {
        // Compact one-line summary; keeps debug logs readable.
        let summary = match text_field {
            Some(t) => format!("type={message_type} text={:?}", t),
            None => format!("type={message_type} keys={:?}", value_keys(&value)),
        };
        logger("debug", format!("realtime msg: {summary}"));
    }

    match message_type {
        "partial_transcript" => {
            if let Some(text) = text_field {
                if state.ttft_ms.is_none() && !text.trim().is_empty() {
                    state.ttft_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                }
                state.partial_text = text.to_string();
                // Show committed + currently in-progress to the user as the live partial.
                let live = merged_live(&state.final_text, text);
                on_partial(live);
            }
        }
        "committed_transcript" | "committed_transcript_with_timestamps" | "final_transcript" => {
            if let Some(text) = text_field {
                if state.ttft_ms.is_none() && !text.trim().is_empty() {
                    state.ttft_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                }
                let had_content_before = !state.final_text.trim().is_empty();
                merge_commit(&mut state.final_text, text);
                // Once a chunk is committed, the partial that produced it is consumed.
                state.partial_text.clear();
                on_partial(state.final_text.clone());
                // Fire end-of-utterance callback the first time a non-empty
                // commit lands (only meaningful in server-VAD mode).
                if !had_content_before && !state.final_text.trim().is_empty() {
                    if let Some(cb) = on_commit {
                        cb();
                    }
                }
            }
        }
        kind if kind.contains("error") || kind == "invalid_request" => {
            let detail = value["error"]
                .as_str()
                .or_else(|| value["message"].as_str())
                .or_else(|| value["error"]["message"].as_str())
                .map(str::to_string)
                .unwrap_or_else(|| value.to_string());
            return Err(anyhow!("ElevenLabs {kind}: {detail}"));
        }
        _ => {
            // Generic guard: if the server returned a payload whose top-level
            // "error" field is non-empty, surface that as an error even when
            // the message_type didn't include "error" in its name.
            if let Some(err_str) = value["error"].as_str() {
                if !err_str.is_empty() {
                    return Err(anyhow!("ElevenLabs error ({message_type}): {err_str}"));
                }
            }
            // audio_metadata, vad_score, ping, etc. — ignore but logger already saw it.
        }
    }
    Ok(())
}

fn value_keys(value: &serde_json::Value) -> Vec<&str> {
    value
        .as_object()
        .map(|obj| obj.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

/// Merge a newly committed chunk into the accumulated committed text.
/// Handles both protocols ElevenLabs has used:
/// - cumulative: each commit starts with the previous one → replace.
/// - incremental: each commit is just the new piece → append with smart spacing.
fn merge_commit(accumulated: &mut String, chunk: &str) {
    let chunk = chunk.trim_end_matches('\n');
    if chunk.is_empty() {
        return;
    }
    if accumulated.is_empty() {
        *accumulated = chunk.to_string();
        return;
    }
    let acc_trim = accumulated.trim();
    // Cumulative: server resends the full transcript so far.
    if chunk == acc_trim || chunk.starts_with(acc_trim) {
        *accumulated = chunk.to_string();
        return;
    }
    // Incremental: append with a single space unless the chunk starts with punctuation.
    let starts_with_punct = chunk
        .chars()
        .next()
        .map(|c| matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '\''))
        .unwrap_or(false);
    let ends_with_space = accumulated.ends_with(char::is_whitespace);
    if !ends_with_space && !starts_with_punct {
        accumulated.push(' ');
    }
    accumulated.push_str(chunk);
}

fn merged_live(committed: &str, partial: &str) -> String {
    let committed = committed.trim();
    let partial = partial.trim();
    if committed.is_empty() {
        return partial.to_string();
    }
    if partial.is_empty() {
        return committed.to_string();
    }
    if partial == committed || partial.starts_with(committed) {
        // Server is emitting cumulative partials.
        return partial.to_string();
    }
    format!("{committed} {partial}")
}

/// ElevenLabs Scribe Realtime occasionally appends a stray single-glyph token after
/// the real utterance (e.g. "The one who got in.D"). Detect a final 1-char fragment
/// that is not preceded by a space and whose char is an isolated letter/digit
/// attached directly to terminal punctuation, and strip it.
fn strip_trailing_single_char_fragment(text: &str) -> String {
    let trimmed = text.trim_end();
    let chars: Vec<char> = trimmed.chars().collect();
    // Need at least "<word><punct><single>" → 3 chars to consider stripping.
    if chars.len() < 3 {
        return text.to_string();
    }
    let last = chars[chars.len() - 1];
    let prev = chars[chars.len() - 2];
    let before_prev = chars[chars.len() - 3];
    let punct_attached_to_word =
        matches!(prev, '.' | '!' | '?') && before_prev.is_alphanumeric();
    if punct_attached_to_word && last.is_alphanumeric() {
        let mut out: String = chars[..chars.len() - 1].iter().collect();
        // Re-attach any trailing whitespace from the original string.
        if text.len() > trimmed.len() {
            out.push_str(&text[trimmed.len()..]);
        }
        return out;
    }
    text.to_string()
}

async fn send_audio_chunk(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    buffer: &RollingAudioBuffer,
    start: Instant,
    end: Instant,
    commit: bool,
    first: bool,
) -> anyhow::Result<bool> {
    let segment = buffer.extract(start, end);
    let samples = to_mono_16k(&segment);
    if samples.is_empty() && !commit {
        return Ok(false);
    }
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    let mut payload = json!({
        "message_type": "input_audio_chunk",
        "audio_base_64": general_purpose::STANDARD.encode(bytes),
        "sample_rate": 16000,
    });
    if commit {
        payload["commit"] = json!(true);
    }
    if first {
        payload["previous_text"] = json!("Voice keyboard dictation");
    }
    ws.send(Message::Text(payload.to_string())).await?;
    Ok(true)
}

async fn fetch_token(settings: &Settings) -> anyhow::Result<String> {
    let url = format!("{}/elevenlabs-token", settings.backend_url.trim_end_matches('/'));
    let value: serde_json::Value = reqwest::Client::new()
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    value["token"]
        .as_str()
        .or_else(|| value["single_use_token"].as_str())
        .or_else(|| value["data"]["token"].as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("token response did not contain a token"))
}

fn scribe_ws_url(settings: &Settings, token: &str, options: &RealtimeOptions) -> String {
    let commit_strategy = if options.server_vad { "auto" } else { "manual" };
    let mut url = format!(
        "wss://api.elevenlabs.io/v1/speech-to-text/realtime?model_id=scribe_v2_realtime&token={}&audio_format=pcm_16000&commit_strategy={}&no_verbatim={}",
        urlencoding::encode(token),
        commit_strategy,
        settings.scribe_no_verbatim,
    );
    if options.server_vad {
        let silence = options.server_vad_silence_ms.unwrap_or(1000);
        url.push_str(&format!("&end_of_speech_silence_ms={}", silence));
        url.push_str(&format!("&silence_threshold_ms={}", silence));
    }
    for term in keyterms(&settings.scribe_keyterms) {
        url.push_str("&keyterms=");
        url.push_str(&urlencoding::encode(&term));
    }
    url
}

pub fn keyterms(raw: &str) -> Vec<String> {
    raw.lines()
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .filter(|term| term.chars().count() <= 20)
        .take(50)
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyterms_drop_empty_and_long_items() {
        let terms = keyterms("Ash, , short\nthis one is definitely far too long");
        assert_eq!(terms, vec!["Ash".to_string(), "short".to_string()]);
    }

    #[test]
    fn merge_commit_handles_cumulative_protocol() {
        let mut acc = String::from("The one who got in");
        merge_commit(&mut acc, "The one who got in.");
        assert_eq!(acc, "The one who got in.");
    }

    #[test]
    fn merge_commit_appends_incremental_chunks() {
        let mut acc = String::from("Hello there");
        merge_commit(&mut acc, "friend");
        assert_eq!(acc, "Hello there friend");
    }

    #[test]
    fn merge_commit_handles_punctuation_chunks() {
        let mut acc = String::from("Hello there");
        merge_commit(&mut acc, ".");
        assert_eq!(acc, "Hello there.");
    }

    #[test]
    fn strip_trailing_single_char_fragment_removes_stray_letter() {
        assert_eq!(
            strip_trailing_single_char_fragment("The one who got in.D"),
            "The one who got in."
        );
        assert_eq!(
            strip_trailing_single_char_fragment("Done.A"),
            "Done."
        );
    }

    #[test]
    fn strip_trailing_single_char_fragment_keeps_clean_text() {
        assert_eq!(
            strip_trailing_single_char_fragment("Hello world."),
            "Hello world."
        );
        assert_eq!(
            strip_trailing_single_char_fragment("A."),
            "A."
        );
    }
}
