use crate::{settings::Settings, types::WindowContext};
use anyhow::anyhow;
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub content: String,
    pub ttft_ms: Option<f64>,
    pub tokens_per_second: Option<f64>,
    pub total_ms: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct StreamingInterpretation {
    pub response: ModelResponse,
    pub streamed_text: String,
    pub used_fallback_prompt: bool,
}

#[derive(Debug, Clone)]
pub struct RecentTextContext {
    pub stage: String,
    pub transcript: String,
    pub output: String,
    pub age_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct AutonomousHistoryItem {
    pub step: u32,
    pub plan: String,
    pub executed_output: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterpretationMode {
    Fast,
    Thinking,
}

impl InterpretationMode {
    pub fn stage_name(self) -> &'static str {
        match self {
            InterpretationMode::Fast => "interpretation",
            InterpretationMode::Thinking => "interpretation-thinking",
        }
    }
}

#[derive(Clone)]
pub struct ModelClient {
    inner: Arc<Inner>,
}

struct Inner {
    http: Client,
    status: Mutex<String>,
}

impl ModelClient {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                http: Client::new(),
                status: Mutex::new("cold".to_string()),
            }),
        }
    }

    pub fn status(&self) -> String {
        self.inner.status.lock().clone()
    }

    pub fn set_status(&self, status: impl Into<String>) {
        *self.inner.status.lock() = status.into();
    }

    pub async fn shutdown(&self, _settings: &Settings) {
        *self.inner.status.lock() = "stopped".to_string();
    }

    pub async fn ensure_running(&self, settings: &Settings) -> anyhow::Result<()> {
        if settings.backend_url.trim().is_empty() {
            *self.inner.status.lock() = "backend url missing".to_string();
            return Err(anyhow!("backend URL is not configured"));
        }
        *self.inner.status.lock() = "online".to_string();
        Ok(())
    }

    pub async fn interpret_streaming_text(
        &self,
        settings: &Settings,
        transcript: &str,
        context: Option<&WindowContext>,
        recent_context: &[RecentTextContext],
        mode: InterpretationMode,
        mut on_text: impl FnMut(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<StreamingInterpretation> {
        self.ensure_running(settings).await?;
        *self.inner.status.lock() = mode.stage_name().to_string();
        let mut used_fallback_prompt = false;
        let body = self.interpret_body(settings, transcript, context, false, recent_context, mode);
        let mut interpreted = match self.chat_with_streaming_text(settings, body, &mut on_text).await
        {
            Ok(ok) => ok,
            Err(primary_err) => {
                let fallback_body =
                    self.interpret_fallback_body(settings, transcript, context, false, mode);
                used_fallback_prompt = true;
                self.chat_with_streaming_text(
                    settings,
                    fallback_body,
                    &mut on_text,
                )
                .await
                .map_err(|fallback_err| {
                    anyhow!(
                        "primary interpretation failed: {primary_err}; fallback interpretation failed: {fallback_err}"
                    )
                })?
            }
        };
        if response_needs_image(&interpreted.response.content)
            && context.and_then(|c| c.cursor_screenshot.as_ref()).is_some()
        {
            let body = if used_fallback_prompt {
                self.interpret_fallback_body(settings, transcript, context, true, mode)
            } else {
                self.interpret_body(settings, transcript, context, true, recent_context, mode)
            };
            interpreted = self
                .chat_with_streaming_text(settings, body, &mut on_text)
                .await?;
        }
        *self.inner.status.lock() = "warm".to_string();
        Ok(StreamingInterpretation {
            used_fallback_prompt,
            ..interpreted
        })
    }

    /// Run a single agentic turn: send the transcript, current context, and (if
    /// provided) recent action history to the model with the autonomous-mode
    /// prompt. The image attached to `context` (if any) is always included since
    /// the agent's main grounding signal is the screenshot.
    pub async fn run_autonomous_turn(
        &self,
        settings: &Settings,
        transcript: &str,
        context: Option<&WindowContext>,
        history: &[AutonomousHistoryItem],
        step_index: u32,
        max_steps: u32,
    ) -> anyhow::Result<ModelResponse> {
        self.ensure_running(settings).await?;
        *self.inner.status.lock() = "autonomous".to_string();
        let prompt = autonomous_prompt(
            transcript,
            context,
            history,
            step_index,
            max_steps,
            &settings.spoken_languages,
            &settings.common_terms,
        );
        let image_attached = context.and_then(|c| c.cursor_screenshot.as_ref()).is_some();
        let mut content = vec![json!({"type": "text", "text": prompt})];
        if let Some(image) = context.and_then(|c| c.cursor_screenshot.as_ref()) {
            content.push(json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:image/png;base64,{}", image.png_base64)
                }
            }));
        }
        let body = json!({
            "model": "local",
            "stream": true,
            "temperature": 0,
            "messages": [{
                "role": "user",
                "content": content,
            }],
            "reasoning": "on",
            "reasoning_budget": settings.autonomous_reasoning_budget,
        });
        let _ = image_attached;
        let mut sink = |_text: &str| -> anyhow::Result<()> { Ok(()) };
        let interpreted = self
            .chat_with_streaming_text(settings, body, &mut sink)
            .await?;
        *self.inner.status.lock() = "warm".to_string();
        Ok(interpreted.response)
    }

    fn interpret_fallback_body(
        &self,
        settings: &Settings,
        transcript: &str,
        context: Option<&WindowContext>,
        force_image: bool,
        mode: InterpretationMode,
    ) -> serde_json::Value {
        // Always attach the cursor screenshot when one is available. The image
        // is a separate payload field (not part of the text), so it doesn't
        // count toward the backend's max-input-chars budget — and many
        // interpretation calls need it to disambiguate vague phrasing or to
        // see what UI element the user is on.
        let image_attached = context
            .map(|c| force_image || c.cursor_screenshot.is_some())
            .unwrap_or(false);
        let prompt = match mode {
            InterpretationMode::Fast => legacy_interpretation_prompt(
                transcript,
                context,
                image_attached,
                &settings.common_terms,
                &settings.spoken_languages,
            ),
            InterpretationMode::Thinking => compact_thinking_prompt(
                transcript,
                context,
                image_attached,
                &settings.common_terms,
                &settings.spoken_languages,
                &[],
            ),
        };
        let mut content = vec![json!({
            "type": "text",
            "text": prompt
        })];
        if image_attached {
            if let Some(image) = context.and_then(|c| c.cursor_screenshot.as_ref()) {
                content.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:image/png;base64,{}", image.png_base64)
                    }
                }));
            }
        }
        json!({
            "model": "local",
            "stream": true,
            "temperature": 0,
            "messages": [{
                "role": "user",
                "content": content
            }]
        })
    }

    fn interpret_body(
        &self,
        settings: &Settings,
        transcript: &str,
        context: Option<&WindowContext>,
        force_image: bool,
        recent_context: &[RecentTextContext],
        mode: InterpretationMode,
    ) -> serde_json::Value {
        // Always attach the cursor screenshot when one is available. The image
        // is a separate payload field (not part of the text), so it doesn't
        // count toward the backend's max-input-chars budget — and many
        // interpretation calls need it to disambiguate vague phrasing or to
        // see what UI element the user is on.
        let image_attached = context
            .map(|c| force_image || c.cursor_screenshot.is_some())
            .unwrap_or(false);
        let prompt = match mode {
            InterpretationMode::Fast => interpretation_prompt(
                transcript,
                context,
                image_attached,
                &settings.common_terms,
                &settings.spoken_languages,
                recent_context,
            ),
            InterpretationMode::Thinking => thinking_interpretation_prompt(
                transcript,
                context,
                image_attached,
                &settings.common_terms,
                &settings.spoken_languages,
                recent_context,
            ),
        };
        let mut content = vec![json!({
            "type": "text",
            "text": prompt
        })];
        if image_attached {
            if let Some(image) = context.and_then(|c| c.cursor_screenshot.as_ref()) {
                content.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:image/png;base64,{}", image.png_base64)
                    }
                }));
            }
        }

        json!({
            "model": "local",
            "stream": true,
            "temperature": 0,
            "messages": [{
                "role": "user",
                "content": content
            }],
            "reasoning": if mode == InterpretationMode::Thinking { "on" } else { "off" }
        })
        .tap_mut(|body| {
            if mode == InterpretationMode::Thinking {
                body["reasoning_budget"] = json!(settings.thinking_handoff_reasoning_budget);
            }
        })
    }

    async fn chat_with_streaming_text(
        &self,
        settings: &Settings,
        body: serde_json::Value,
        on_text: &mut impl FnMut(&str) -> anyhow::Result<()>,
    ) -> anyhow::Result<StreamingInterpretation> {
        let url = format!("{}/ai", settings.backend_url.trim_end_matches('/'));
        let mut payload = openrouter_payload_from_chat_body(&body);
        if !settings.online_model.trim().is_empty() {
            payload["model"] = json!(settings.online_model.trim());
        }
        let started = Instant::now();
        let response = self
            .inner
            .http
            .post(url)
            .json(&payload)
            .timeout(Duration::from_secs(120))
            .send()
            .await?;
        let status = response.status();
        let content = response.text().await?;
        if !status.is_success() {
            return Err(anyhow!("online model request failed ({status}): {content}"));
        }
        let total_ms = started.elapsed().as_secs_f64() * 1000.0;
        if content.trim().is_empty() {
            return Err(anyhow!("online model returned an empty response"));
        }
        on_text(&content)?;
        Ok(StreamingInterpretation {
            response: ModelResponse {
                content: content.trim().to_string(),
                ttft_ms: Some(total_ms),
                tokens_per_second: None,
                total_ms: Some(total_ms),
            },
            streamed_text: String::new(),
            used_fallback_prompt: false,
        })
    }
}

fn openrouter_payload_from_chat_body(body: &serde_json::Value) -> serde_json::Value {
    let mut text = String::new();
    let mut images = Vec::new();
    if let Some(content) = body["messages"][0]["content"].as_array() {
        for part in content {
            if let Some(part_text) = part["text"].as_str() {
                text.push_str(part_text);
            }
            if let Some(url) = part["image_url"]["url"].as_str() {
                images.push(json!(url));
            }
        }
    }
    if text.is_empty() {
        text = body["prompt"]
            .as_str()
            .or_else(|| body["text"].as_str())
            .unwrap_or_default()
            .to_string();
    }
    let reasoning_on = matches!(
        body["reasoning"].as_str(),
        Some("on") | Some("true") | Some("enabled")
    );
    let mut payload = json!({
        "text": text,
        "temperature": 0.2,
        "max_tokens": 1000,
        "reasoning": reasoning_on,
        "thinking": reasoning_on,
    });
    if !images.is_empty() {
        payload["images"] = json!(images);
    }
    payload
}

trait JsonValueTapMut {
    fn tap_mut(self, f: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value;
}

impl JsonValueTapMut for serde_json::Value {
    fn tap_mut(mut self, f: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value {
        f(&mut self);
        self
    }
}

pub fn transcription_prompt(context: Option<&WindowContext>, spoken_languages: &str) -> String {
    let context_hint = context
        .map(|c| {
            let kind = match detect_context_kind(Some(c)) {
                ContextKind::CmdPrompt => "a Windows Command Prompt",
                ContextKind::PowerShell => "a PowerShell terminal",
                ContextKind::BrowserAddressBar => "a browser address/search bar",
                ContextKind::SearchBox => "a search box",
                ContextKind::Generic => "",
            };
            if kind.is_empty() {
                String::new()
            } else {
                format!("\nContext hint: the user is dictating into {kind}; the audio may include short shell commands, URLs, search queries, or shortcut names like 'control c'.")
            }
        })
        .unwrap_or_default();
    let lang = spoken_languages.trim();
    let lang_hint = if lang.is_empty() {
        String::new()
    } else {
        format!(
            "\nSpoken language hint: the user may speak {lang}. Prefer only these languages when decoding ambiguous audio. Keep the original spoken language exactly as spoken, do not translate, do not paraphrase, do not romanize, and do not drift into another language unless the audio clearly does so."
        )
    };
    format!(
        "Transcribe exactly what was said. Return only a JSON object: {{\"transcript\":\"...\"}}.{lang_hint}{context_hint}"
    )
}

enum ContextKind {
    CmdPrompt,
    PowerShell,
    BrowserAddressBar,
    SearchBox,
    Generic,
}

fn detect_context_kind(context: Option<&WindowContext>) -> ContextKind {
    let Some(ctx) = context else {
        return ContextKind::Generic;
    };
    let app = ctx.app_name.to_ascii_lowercase();
    let title = ctx.title.to_ascii_lowercase();

    if app.contains("cmd.exe") || title.contains("command prompt") {
        return ContextKind::CmdPrompt;
    }
    if app.contains("powershell") || app.contains("pwsh") || title.contains("powershell") {
        return ContextKind::PowerShell;
    }
    if app.contains("windowsterminal") || app.contains("windows terminal") {
        return if title.contains("cmd") || title.contains("command prompt") {
            ContextKind::CmdPrompt
        } else {
            ContextKind::PowerShell
        };
    }

    let is_browser = app.contains("chrome")
        || app.contains("msedge")
        || app.contains("firefox")
        || app.contains("brave")
        || app.contains("opera")
        || app.contains("vivaldi");

    if let Some(ft) = &ctx.focused_text {
        let class = ft.class_name.as_deref().unwrap_or("").to_ascii_lowercase();
        let name = ft
            .element_name
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let aid = ft
            .automation_id
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let p_name = ft.parent_name.as_deref().unwrap_or("").to_ascii_lowercase();
        let p_class = ft
            .parent_class
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let ctype = ft
            .control_type
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();

        // Browser address / omnibox / urlbar — broader heuristics now using AutomationId + parent
        if is_browser {
            let is_address = class.contains("omnibox")
                || class.contains("urlbar")
                || aid.contains("urlbar")
                || aid.contains("address")
                || aid.contains("omnibox")
                || aid == "urlinput"
                || name.contains("address")
                || name.contains("location")
                || name.contains("address and search")
                || p_name.contains("address")
                || p_name.contains("navigation")
                || p_class.contains("omnibox")
                || p_class.contains("urlbar");
            if is_address {
                return ContextKind::BrowserAddressBar;
            }
        }

        // In-page or app search boxes (Amazon search, YouTube search, file explorer search, etc.)
        let looks_like_search =
            (ctype.contains("edit") || ctype.contains("text") || ctype.is_empty())
                && (name.contains("search")
                    || aid.contains("search")
                    || p_name.contains("search")
                    || p_class.contains("search"))
                && !name.contains("search results");
        if looks_like_search {
            return ContextKind::SearchBox;
        }
    }

    ContextKind::Generic
}

fn terminal_extra_instructions(shell: &str) -> String {
    let is_ps = shell == "powershell";
    let (list, list_all, cd, del, show, clear) = if is_ps {
        ("Get-ChildItem", "Get-ChildItem -Force", "Set-Location", "Remove-Item", "Get-Content", "Clear-Host")
    } else {
        ("dir", "dir /a", "cd", "del", "type", "cls")
    };
    format!(
        "TERMINAL ({}): output a {} shell command + {{{{Enter}}}}. Map natural phrasing to commands. Mappings: list -> {}{{{{Enter}}}} | list all -> {}{{{{Enter}}}} | go to X -> {} X{{{{Enter}}}} | up -> cd ..{{{{Enter}}}} | delete X -> {} X{{{{Enter}}}} | show X -> {} X{{{{Enter}}}} | clear -> {}{{{{Enter}}}} | mkdir X -> mkdir X{{{{Enter}}}} | open X in vscode -> code X{{{{Enter}}}} | run python X -> python X{{{{Enter}}}} | git status/add/commit/push -> the literal git command + {{{{Enter}}}} | npm install/build/dev -> npm i / npm run build / npm run dev + {{{{Enter}}}} | ip address -> ipconfig{{{{Enter}}}}.\n",
        if is_ps { "PowerShell" } else { "cmd" },
        if is_ps { "PowerShell" } else { "cmd" },
        list, list_all, cd, del, show, clear,
    )
}

fn browser_address_extra_instructions() -> String {
    "ADDRESS BAR: output a full URL or search query + {{Enter}} when navigation intent is strong. Spaces in queries -> +. Patterns: search X / google X -> https://www.google.com/search?q=X{{Enter}} | search amazon for X -> https://www.amazon.in/s?k=X{{Enter}} | search youtube for X -> https://www.youtube.com/results?search_query=X{{Enter}} | wikipedia X -> https://en.wikipedia.org/wiki/X{{Enter}} | github X -> https://github.com/search?q=X{{Enter}} | maps to X -> https://maps.google.com/maps?q=X{{Enter}} | open gmail/youtube/netflix/twitter/linkedin/whatsapp web/github/amazon/drive/docs/sheets/chatgpt -> the canonical site URL + {{Enter}}. Bare brand/domain -> https://... + {{Enter}}. Inline edits inside an existing URL -> only the missing fragment, no {{Enter}}.\n".to_string()
}

pub fn interpretation_prompt(
    transcript: &str,
    context: Option<&WindowContext>,
    image_attached: bool,
    common_terms: &str,
    spoken_languages: &str,
    recent_context: &[RecentTextContext],
) -> String {
    few_shot_interpretation_prompt(
        transcript,
        context,
        image_attached,
        common_terms,
        spoken_languages,
        recent_context,
    )
}

pub fn thinking_interpretation_prompt(
    transcript: &str,
    context: Option<&WindowContext>,
    image_attached: bool,
    common_terms: &str,
    spoken_languages: &str,
    recent_context: &[RecentTextContext],
) -> String {
    compact_thinking_prompt(
        transcript,
        context,
        image_attached,
        common_terms,
        spoken_languages,
        recent_context,
    )
}

fn few_shot_interpretation_prompt(
    transcript: &str,
    context: Option<&WindowContext>,
    image_attached: bool,
    common_terms: &str,
    spoken_languages: &str,
    recent_context: &[RecentTextContext],
) -> String {
    let context_text = compact_window_context(context, image_attached);
    let common_terms_section = if common_terms.trim().is_empty() {
        String::new()
    } else {
        format!("Terms: {}\n", clip_prompt_text(&common_terms.trim().replace('\n', ", "), 200))
    };
    let spoken_language_section = if spoken_languages.trim().is_empty() {
        String::new()
    } else {
        format!(
            "Languages: {}. Keep output in the same language as the spoken request/selection unless translation is requested.\n",
            spoken_languages.trim()
        )
    };
    let recent_context_section = format_recent_context(recent_context);
    let extra = match detect_context_kind(context) {
        ContextKind::CmdPrompt => terminal_extra_instructions("cmd"),
        ContextKind::PowerShell => terminal_extra_instructions("powershell"),
        ContextKind::BrowserAddressBar => browser_address_extra_instructions(),
        ContextKind::SearchBox => {
            "SEARCH BOX: output only the query text + {{Enter}}.\n".to_string()
        }
        ContextKind::Generic => String::new(),
    };
    let image_section = if image_attached {
        "\n\
Multimodal: combine transcript + selection + cursor (red marker) + screenshot. The image disambiguates vague references ('this', 'that', 'the country name'). Treat the image as ground truth when UIA data is missing.\n\
Closing keystroke: finish the user's intent. URLs / search queries → end with {{Enter}}. Shell commands → end with {{Enter}}. Inline edits in the middle of text → no {{Enter}}.\n\n"
    } else {
        "\nClosing keystroke rule: if the user dictates a URL, search query, or shell command, end the output with {{Enter}} so it actually submits. Inline edits inside existing text → no {{Enter}}.\n\n"
    };
    format!(
        "You are a voice keyboard interpreter.\n\
Return ONLY the exact text to type or a shortcut token like {{{{Enter}}}}, {{{{Ctrl+Z}}}}, {{{{Ctrl+A}}}}. No JSON, no quotes, no explanation.\n\
{image_section}\
Rules:\n\
- Whole transcript is a shortcut name (press enter, undo, copy, paste, select all, tab, escape, backspace, delete, arrow keys, ctrl+letter) -> emit only the shortcut token. ASR confusions: 'and do'=undo, 'do control c'=ctrl c.\n\
- Selected text present -> output the replacement only.\n\
- Field already contains the target -> don't repeat it.\n\
- Address bar / search box -> URL or query + {{{{Enter}}}}. Inline edits inside existing URL/text -> only the missing fragment, no {{{{Enter}}}}.\n\
- Terminal -> the likely short command + {{{{Enter}}}}.\n\
- Use text before/after cursor for spacing & capitalisation. Start of empty field or after sentence punctuation -> capitalise first word. After a word char and new word starts -> add one leading space. Mid-email/URL/word -> continue inline.\n\
- 'next line' / 'new line' -> {{{{Enter}}}}. 'new paragraph' -> {{{{Enter}}}}{{{{Enter}}}}.\n\
- No duplicate spaces or punctuation.\n\
- Meta-instruction unwrap: when the transcript itself describes adding/inserting content ('add another step/item/bullet/point/line/row here (that says/to/for/about) X', 'put X here', 'write X here', 'insert X', 'new item X', 'add a todo to X'), output ONLY X (the content), never the wrapper phrase. The wrapper words ('add another step here to', 'write here that', etc.) are the user's intent to type, not text to be typed. Strip leading filler ('to', 'that says', 'saying', 'about', 'for') from X. Capitalize and punctuate X as a standalone item. If the cursor is on a list/bullet line, do not prepend a bullet marker — the editor adds it. Add a closing {{{{Enter}}}} ONLY if the transcript says 'and press enter' or 'and a new line'; otherwise no trailing Enter (the user may want to keep editing the item).\n\
\n\
Examples (Address bar = AB, Search box = SB, Terminal = T, Field state shows what's already typed):\n\
press enter -> {{{{Enter}}}}\n\
and do -> {{{{Ctrl+Z}}}}\n\
select all -> {{{{Ctrl+A}}}}\n\
delete this -> {{{{Delete}}}}\n\
gmail.com<<<CURSOR>>> + press enter -> {{{{Enter}}}}\n\
jane.doe@<<<CURSOR>>> + gmail dot com -> gmail.com\n\
AB + gmail dot com -> gmail.com{{{{Enter}}}}\n\
AB + open youtube -> https://www.youtube.com{{{{Enter}}}}\n\
AB + search amazon for laptops -> https://www.amazon.in/s?k=laptops{{{{Enter}}}}\n\
AB + search google for docs -> https://www.google.com/search?q=docs{{{{Enter}}}}\n\
SB + red running shoes -> red running shoes{{{{Enter}}}}\n\
T + list ip address -> ipconfig{{{{Enter}}}}\n\
Hello<<<CURSOR>>> + world ->  world\n\
Hello. <<<CURSOR>>> + how are you -> How are you?\n\
<<<SELECTED:this are bad sentence.>>> + fix the grammar -> This is a bad sentence.\n\
<<<SELECTED:good morning team>>> + translate to spanish -> Buenos dias, equipo.\n\
Add another step here to remove the unnecessary parts of video -> Remove the unnecessary parts of video\n\
write a bullet here that says buy milk -> Buy milk\n\
put a new line here saying meeting at 5 pm -> Meeting at 5 pm\n\
add a todo to call the dentist -> Call the dentist\n\
new item finalize the slides and press enter -> Finalize the slides{{{{Enter}}}}\n\
\n\
{spoken_language_section}{common_terms_section}{recent_context_section}{extra}{context_text}\n\
Transcript: {transcript}\n\
Output:",
        spoken_language_section = spoken_language_section,
        common_terms_section = common_terms_section,
        recent_context_section = recent_context_section,
        extra = extra,
        context_text = context_text,
        transcript = transcript,
        image_section = image_section,
    )
}

fn compact_thinking_prompt(
    transcript: &str,
    context: Option<&WindowContext>,
    image_attached: bool,
    common_terms: &str,
    spoken_languages: &str,
    recent_context: &[RecentTextContext],
) -> String {
    let context_text = format_window_context(context, image_attached);
    let common_terms_section = if common_terms.trim().is_empty() {
        String::new()
    } else {
        format!("Common terms:\n{}\n\n", common_terms.trim())
    };
    let spoken_language_section = if spoken_languages.trim().is_empty() {
        String::new()
    } else {
        format!(
            "Spoken languages: {}. Preserve the current language and script unless the transcript explicitly asks for translation. If the user asks to translate selected text, return only the translated text in the requested language. If a large amount of text is selected and no translation was requested, keep the selected text in its original language.\n\n",
            spoken_languages.trim()
        )
    };
    let recent_context_section = format_recent_context(recent_context);
    let image_section = if image_attached {
        "\nMultimodal: combine transcript + selection + cursor (red marker) + screenshot. The image disambiguates vague references like 'this' / 'that line' / 'the number'. Finish with the right closing keystroke ({{Enter}} for URLs, queries, commands; nothing for inline edits).\n\n"
    } else {
        "\nFinish the user's intent with the appropriate closing keystroke: URL / query / command → end with {{Enter}}. Inline edits inside existing text → no {{Enter}}.\n\n"
    };
    format!(
        "You are the rewrite handoff for a voice keyboard.\n\
Return only the final text to paste, or a shortcut token if the user explicitly asks for a key press.\n\
Do not explain. Do not return JSON. Do not add notes.\n\
{image_section}\
Use the transcript as the instruction. Prefer transforming selected text when it exists.\n\
Look at the cursor context to preserve spacing, punctuation, and capitalization.\n\
Do not repeat stale text from recent history unless it is clearly needed.\n\
When selected text exists, focus on that selected text and only the nearby before/after snippets.\n\
For long selected passages, preserve the original language and script unless the transcript explicitly asks for translation.\n\
\n\
Few-shot examples:\n\
Selected text: this are bad sentence.\n\
Transcript: fix the grammar\n\
Output: This is a bad sentence.\n\
\n\
Selected text: we done the work yesterday and it are fine\n\
Transcript: rewrite this professionally\n\
Output: We completed the work yesterday, and it is in good shape.\n\
\n\
Selected text: buenos dias equipo\n\
Transcript: translate to english\n\
Output: Good morning, team.\n\
\n\
Selected text: good morning team\n\
Transcript: translate this also into spanish\n\
Output: Buenos dias, equipo.\n\
\n\
Selected text: the launch is tomorrow. please make it shorter.\n\
Transcript: shorten this\n\
Output: Launch is tomorrow.\n\
\n\
Transcript: press enter\n\
Output: {{{{Enter}}}}\n\
\n\
Selected text: (none)\n\
Transcript: add another step here to remove the unnecessary parts of video\n\
Output: Remove the unnecessary parts of video\n\
\n\
Selected text: (none)\n\
Transcript: write a bullet here that says buy milk\n\
Output: Buy milk\n\
\n\
Meta-instruction rule: when the transcript itself describes adding a new step/item/bullet/point/line ('add another step here to X', 'write a bullet that says X', 'put a new line saying X', 'add a todo to X', 'insert X here'), output ONLY X — never the wrapper phrase. Strip leading filler ('to', 'that says', 'saying', 'about'). Capitalize and punctuate X as a standalone item. Add a trailing {{{{Enter}}}} only if the transcript explicitly asks for one.\n\
\n\
{spoken_language_section}{common_terms_section}{recent_context_section}{context_text}\n\
Transcript: {transcript}\n\
Final output:",
        spoken_language_section = spoken_language_section,
        common_terms_section = common_terms_section,
        recent_context_section = recent_context_section,
        context_text = context_text,
        transcript = transcript,
        image_section = image_section,
    )
}

fn legacy_interpretation_prompt(
    transcript: &str,
    context: Option<&WindowContext>,
    image_attached: bool,
    common_terms: &str,
    spoken_languages: &str,
) -> String {
    build_interpretation_prompt(
        transcript,
        context,
        image_attached,
        common_terms,
        spoken_languages,
        &[],
        InterpretationMode::Fast,
    )
}

fn build_interpretation_prompt(
    transcript: &str,
    context: Option<&WindowContext>,
    image_attached: bool,
    common_terms: &str,
    spoken_languages: &str,
    recent_context: &[RecentTextContext],
    mode: InterpretationMode,
) -> String {
    let context_text = format_window_context(context, image_attached);
    let common_terms_section = if common_terms.trim().is_empty() {
        String::new()
    } else {
        format!(
            "Common terms to keep in mind for this user:\n{}\n",
            common_terms.trim()
        )
    };
    let spoken_language_section = if spoken_languages.trim().is_empty() {
        String::new()
    } else {
        format!(
            "Spoken language context:\nThe user's dictated audio may be in {}. Respect these languages when resolving ambiguous words. Do not \"correct\" into another language unless the transcript clearly requires it.\n\n",
            spoken_languages.trim()
        )
    };
    let recent_context_section = format_recent_context(recent_context);
    let extra = match detect_context_kind(context) {
        ContextKind::CmdPrompt => terminal_extra_instructions("cmd"),
        ContextKind::PowerShell => terminal_extra_instructions("powershell"),
        ContextKind::BrowserAddressBar => browser_address_extra_instructions(),
        ContextKind::SearchBox => "\n=== SEARCH BOX — ACTIVE ===\nThe focused field is a search input. Output the literal search query text (no URL, no quotes) followed by {{Enter}} to submit. Example: 'red running shoes' -> red running shoes{{Enter}}.\n=== END SEARCH BOX ===\n".to_string(),
        ContextKind::Generic => String::new(),
    };
    let mode_prefix = match mode {
        InterpretationMode::Fast => "You are a safe voice keyboard interpreter. Read the transcript carefully first, then use context only to resolve ambiguity.",
        InterpretationMode::Thinking => "You are a careful rewrite and editing assistant inside a voice keyboard. Think through the requested transformation, but return only the final pasteable result with no explanation.",
    };
    let mode_rules = match mode {
        InterpretationMode::Fast => String::new(),
        InterpretationMode::Thinking => "\nTHINKING HANDOFF MODE:\n- Use the transcript as an instruction applied to the selected text or nearby field content.\n- Prefer rewriting, polishing, summarizing, translating, or grammar correction over shortcut execution unless the request is clearly just a key press.\n- Return only the final text to paste, or a shortcut token if the user explicitly asked for a key press.\n- Preserve the meaning of the source text unless the transcript explicitly asks for a stronger transformation.\n".to_string(),
    };
    format!(
        "{mode_prefix}\n\
Return plain text only. No JSON, Markdown, explanations, code fences, labels, or quotes. Output only what should be typed or the shortcut token.\n\
\n\
{mode_rules}\n\
{spoken_language_section}\
\n\
CRITICAL RULE — DO NOT ECHO EXISTING FIELD CONTENT:\n\
The 'Current field state' shows a marker <<<CURSOR>>> or <<<SELECTED:...>>> with text around it.\n\
ALL text shown around those markers is ALREADY TYPED in the field. The user can already see it.\n\
Your job is to output ONLY what should be ADDED at the cursor, or what KEY should be PRESSED, or what should REPLACE the selection.\n\
NEVER re-output text that already appears in the field state. NEVER re-construct a URL or query that the field already contains.\n\
Examples:\n\
  Field state: 'gmail.com<<<CURSOR>>>' + transcript 'press enter' → output {{{{Enter}}}} (NOT 'gmail.com{{{{Enter}}}}').\n\
  Field state: 'Robotics Group NIT<<<CURSOR>>>' + transcript 'press enter' → output {{{{Enter}}}}.\n\
  Field state: 'jane.doe@<<<CURSOR>>>' + transcript 'gmail dot com' → output gmail.com (cursor is mid-text, no Enter).\n\
  Field state: '<<<SELECTED:hello world>>>' + transcript 'goodbye' → output goodbye (replaces the selection).\n\
  Field state: '(empty)' + transcript 'open YouTube' → output https://www.youtube.com{{{{Enter}}}}.\n\
  Field state: '(empty)' + transcript 'hello there' → output Hello there.\n\
  Field state: 'Hello<<<CURSOR>>>' + transcript 'world' → output  world.\n\
  Field state: 'Hello <<<CURSOR>>>' + transcript 'world' → output world.\n\
  Field state: 'Hello. <<<CURSOR>>>' + transcript 'how are you' → output How are you?\n\
\n\
\n\
STEP 1 — DIRECT KEY PRESS / VOICE COMMAND (HIGHEST PRIORITY — when the WHOLE transcript matches one of these, output ONLY the shortcut token, ignore field content, address bar, search box, terminal modes, everything):\n\
DIRECT KEY PRESSES (transcript is just the key name, possibly preceded by 'press' or 'hit'):\n\
- 'enter' / 'press enter' / 'hit enter' / 'submit' / 'go' / 'return' → {{{{Enter}}}}.\n\
- 'tab' / 'press tab' → {{{{Tab}}}}.\n\
- 'escape' / 'esc' / 'press escape' → {{{{Escape}}}}.\n\
- 'backspace' / 'press backspace' → {{{{Backspace}}}}.\n\
- 'space' / 'press space' / 'space bar' → {{{{Space}}}}.\n\
- 'up' / 'press up' / 'arrow up' → {{{{Up}}}}.\n\
- 'down' / 'press down' / 'arrow down' → {{{{Down}}}}.\n\
- 'left' / 'press left' / 'arrow left' → {{{{Left}}}}.\n\
- 'right' / 'press right' / 'arrow right' → {{{{Right}}}}.\n\
- 'home' / 'press home' → {{{{Home}}}}. 'end' / 'press end' → {{{{End}}}}.\n\
- 'page up' / 'pageup' → {{{{PageUp}}}}. 'page down' / 'pagedown' → {{{{PageDown}}}}.\n\
\n\
CTRL / ALT SHORTCUTS (transcript is the modifier+letter, no other content):\n\
- 'control c' / 'ctrl c' / 'ctrl see' / 'control see' / 'copy' / 'copy this' / 'copy that' → {{{{Ctrl+C}}}}.\n\
- 'control x' / 'ctrl x' / 'cut' / 'cut this' → {{{{Ctrl+X}}}}.\n\
- 'control v' / 'ctrl v' / 'paste' → {{{{Ctrl+V}}}}.\n\
- 'control z' / 'ctrl z' / 'undo' → {{{{Ctrl+Z}}}}.\n\
- 'control y' / 'ctrl y' / 'redo' → {{{{Ctrl+Y}}}}.\n\
- 'control a' / 'ctrl a' / 'select all' → {{{{Ctrl+A}}}}.\n\
- 'control s' / 'ctrl s' / 'save' → {{{{Ctrl+S}}}}.\n\
- 'control f' / 'ctrl f' / 'find' / 'search this page' → {{{{Ctrl+F}}}}.\n\
- 'control t' / 'ctrl t' / 'new tab' → {{{{Ctrl+T}}}}.\n\
- 'control w' / 'ctrl w' / 'close tab' → {{{{Ctrl+W}}}}.\n\
- 'alt tab' → {{{{Alt+Tab}}}}.\n\
- A spelled-out 'control + LETTER' / 'ctrl + LETTER' → {{{{Ctrl+LETTER}}}}.\n\
\n\
DELETE / CLEAR INTENT:\n\
- 'delete this' / 'delete selected' / 'delete that' / 'remove this' / 'erase this' / 'clear this' → {{{{Delete}}}}.\n\
\n\
WHEN STEP 1 MATCHES, STOP. Output only the shortcut token. Do NOT echo any field content.\n\
\n\
STEP 2 — WRAPPING IN BRACKETS (look for the phrase 'in brackets', 'in square brackets', 'in curly braces'):\n\
- The content BEFORE 'in brackets' / 'in square brackets' is wrapped: 'hello world in brackets' → [hello world]; 'write hello in brackets' → write [hello].\n\
- 'in brackets' after a preposition or verb applies to the following content: 'write in brackets if that is there' → write [if that is there].\n\
- 'in curly braces': 'hello in curly braces' → {{hello}}.\n\
\n\
STEP 3 — GENERAL DICTATION:\n\
- For key presses embed shortcut tokens: {{{{Enter}}}}, {{{{Tab}}}}, {{{{Escape}}}}, {{{{Backspace}}}}, {{{{Delete}}}}.\n\
- Numeric values: 'number five' → 5; 'five hundred' → 500.\n\
- Normalize spoken email addresses: 'jane dot doe at example dot com' → jane.doe@example.com.\n\
- Normalize spoken domains: 'gmail dot com' → gmail.com{{{{Enter}}}}; 'amazon dot in' → amazon.in{{{{Enter}}}}. Brand in address bar: 'Netflix' → netflix.com{{{{Enter}}}}.\n\
- 'next line' / 'new line' → {{{{Enter}}}}. 'next paragraph' → {{{{Enter}}}}{{{{Enter}}}}.\n\
- 'press enter' / 'submit' / 'go' / 'search' (alone) → {{{{Enter}}}}.\n\
- 'tab' alone / 'press tab' → {{{{Tab}}}}.\n\
- Shell/terminal commands MUST always end with {{{{Enter}}}}: 'list files' → dir{{{{Enter}}}} or ls{{{{Enter}}}}.\n\
- In a browser address bar, append {{{{Enter}}}} for domains, strong navigation requests, and clear search intent. Do not append {{{{Enter}}}} for partial inline edits or when the current field already fully contains the intended destination.\n\
- Do not spell key names as ordinary text when a key press is intended.\n\
- Do not add padding spaces or repeat output already visible in context.\n\
\n\
STEP 4 — PUNCTUATION AND CAPITALISATION (use text_before_cursor / text_after_cursor):\n\
- Cursor mid-document (text_after_cursor non-empty) → no terminal punctuation unless dictated.\n\
- At the beginning of an empty field or right after sentence-ending punctuation, capitalise the first word unless the dictated content is intentionally lowercase.\n\
- If text_before_cursor already ends with a space, do not add another leading space.\n\
- If text_before_cursor ends in a word character and the dictated output starts a new word, insert one leading space.\n\
- If text_before_cursor ends mid-word or with connector punctuation like @ . / - _, continue inline with no extra space.\n\
- Preserve surrounding punctuation style and avoid duplicate spaces or duplicate punctuation.\n\
- Match the punctuation style of surrounding text.\n\
\n\
If an attached image is present, use the red cursor marker as cursor/insertion context.\n\
If image context is required and no image is attached, output {{{{NEEDS_IMAGE}}}}.\n\
{common_terms_section}{recent_context_section}{extra}{context_text}\n\
Transcript: {transcript}",
        mode_prefix = mode_prefix,
        mode_rules = mode_rules,
        spoken_language_section = spoken_language_section,
        common_terms_section = common_terms_section,
        recent_context_section = recent_context_section,
        extra = extra,
        context_text = context_text,
        transcript = transcript,
    )
}

fn format_recent_context(recent_context: &[RecentTextContext]) -> String {
    if recent_context.is_empty() {
        return String::new();
    }
    let items = recent_context
        .iter()
        .map(|item| {
            format!(
                "- {} from {}s ago | transcript: {} | output: {}",
                item.stage,
                item.age_seconds,
                clip_prompt_text(&item.transcript.replace('\n', " "), 140),
                clip_prompt_text(&item.output.replace('\n', " "), 140)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Prior recent text interactions:\n{}\nUse these only for continuity. Do not repeat stale text unless the new transcript clearly asks for it.\n\n",
        items
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcription_prompt_mentions_spoken_languages() {
        let prompt = transcription_prompt(None, "English, Hindi");
        assert!(prompt.contains("English, Hindi"));
        assert!(prompt.contains("do not translate"));
    }

    #[test]
    fn interpretation_prompt_includes_recent_context() {
        let prompt = interpretation_prompt(
            "rewrite this",
            None,
            false,
            "",
            "English",
            &[RecentTextContext {
                stage: "interpretation".to_string(),
                transcript: "rewrite this paragraph".to_string(),
                output: "A polished paragraph".to_string(),
                age_seconds: 8,
            }],
        );
        assert!(prompt.contains("Prior recent text interactions"));
        assert!(prompt.contains("rewrite this paragraph"));
    }

    #[test]
    fn thinking_prompt_contains_handoff_mode() {
        let prompt =
            thinking_interpretation_prompt("fix the grammar", None, false, "", "English", &[]);
        assert!(prompt.contains("rewrite handoff"));
        assert!(prompt.contains("Final output:"));
        assert!(prompt.contains("fix the grammar"));
    }
}

/// Prompt for autonomous / agentic mode. Compact on purpose — the backend
/// caps input around 6000 characters, so we keep the rules terse and trim the
/// window context aggressively.
pub fn autonomous_prompt(
    transcript: &str,
    context: Option<&WindowContext>,
    history: &[AutonomousHistoryItem],
    step_index: u32,
    max_steps: u32,
    spoken_languages: &str,
    common_terms: &str,
) -> String {
    let image_attached = context.and_then(|c| c.cursor_screenshot.as_ref()).is_some();
    let context_text = compact_window_context(context, image_attached);
    let language_section = if spoken_languages.trim().is_empty() {
        String::new()
    } else {
        format!("Languages: {}.\n", spoken_languages.trim())
    };
    let common_terms_section = if common_terms.trim().is_empty() {
        String::new()
    } else {
        format!(
            "Terms: {}\n",
            clip_prompt_text(&common_terms.trim().replace('\n', ", "), 200)
        )
    };
    let history_section = if history.is_empty() {
        String::new()
    } else {
        let lines: Vec<String> = history
            .iter()
            .map(|h| {
                format!(
                    "- s{}: {} | {}",
                    h.step,
                    clip_prompt_text(&h.plan.replace('\n', " "), 90),
                    clip_prompt_text(&h.executed_output.replace('\n', " "), 120)
                )
            })
            .collect();
        format!("Prior steps:\n{}\n", lines.join("\n"))
    };
    let step_section = format!("Step {}/{}.\n", step_index + 1, max_steps);

    format!(
        "You are an autonomous keyboard agent on Windows. The user drew a circle, so act agentically.\n\
\n\
RULES:\n\
- Read the spoken instruction + screenshot + selected text + cursor (red marker) and emit the next batch of keystrokes.\n\
- Always finish the user's intent with the appropriate closing keystroke: a URL or search query gets {{Enter}}; opening Find ({{Ctrl+F}}) needs {{Enter}} to jump then {{Escape}} to close; a shell command ends with {{Enter}}; pressing a single key just emits its shortcut.\n\
- Use shortcuts freely to navigate: {{Ctrl+L}} (address bar), {{Ctrl+F}} (find), {{Ctrl+H}} (find/replace), {{Ctrl+T}}/{{Ctrl+W}} (tabs), {{Ctrl+A}}/{{Ctrl+C}}/{{Ctrl+V}}/{{Ctrl+Z}}, arrow keys, {{Home}}/{{End}}/{{PageDown}}/{{Tab}}/{{Enter}}/{{Escape}}.\n\
- Prefer {{Ctrl+F}} over scrolling for jumping to known text. Use a 4-8 char unique anchor.\n\
- Output JSON only, no prose, no markdown:\n\
{{\"plan\":\"...\",\"actions\":[{{\"type\":\"text\",\"value\":\"...\"}},{{\"type\":\"shortcut\",\"keys\":[\"Ctrl\",\"F\"]}}],\"continue\":false,\"reason_to_stop\":\"...\"}}\n\
- continue=true requests another turn with a fresh screenshot (use when next step depends on the resulting UI). continue=false ends the task.\n\
- Keyboard only. Never destructive (no file delete, Win+R, killing processes).\n\
\n\
EXAMPLES:\n\
Spoken: \"open google.com\"  -> {{\"plan\":\"navigate to google\",\"actions\":[{{\"type\":\"shortcut\",\"keys\":[\"Ctrl\",\"L\"]}},{{\"type\":\"text\",\"value\":\"google.com\"}},{{\"type\":\"shortcut\",\"keys\":[\"Enter\"]}}],\"continue\":false,\"reason_to_stop\":\"loaded\"}}\n\
Spoken: \"search amazon for laptops\"  -> {{\"plan\":\"amazon search\",\"actions\":[{{\"type\":\"shortcut\",\"keys\":[\"Ctrl\",\"L\"]}},{{\"type\":\"text\",\"value\":\"https://www.amazon.in/s?k=laptops\"}},{{\"type\":\"shortcut\",\"keys\":[\"Enter\"]}}],\"continue\":false,\"reason_to_stop\":\"done\"}}\n\
Spoken: \"replace teh with the\"  -> {{\"plan\":\"find-replace\",\"actions\":[{{\"type\":\"shortcut\",\"keys\":[\"Ctrl\",\"H\"]}},{{\"type\":\"text\",\"value\":\"teh\"}},{{\"type\":\"shortcut\",\"keys\":[\"Tab\"]}},{{\"type\":\"text\",\"value\":\"the\"}},{{\"type\":\"shortcut\",\"keys\":[\"Alt\",\"A\"]}},{{\"type\":\"shortcut\",\"keys\":[\"Escape\"]}}],\"continue\":false,\"reason_to_stop\":\"replaced\"}}\n\
Spoken: \"jump to the conclusion section\"  -> {{\"plan\":\"find heading\",\"actions\":[{{\"type\":\"shortcut\",\"keys\":[\"Ctrl\",\"F\"]}},{{\"type\":\"text\",\"value\":\"Conclusion\"}},{{\"type\":\"shortcut\",\"keys\":[\"Enter\"]}},{{\"type\":\"shortcut\",\"keys\":[\"Escape\"]}}],\"continue\":false,\"reason_to_stop\":\"at heading\"}}\n\
Spoken: \"open gmail and start an email\" (step 1)  -> {{\"plan\":\"open gmail\",\"actions\":[{{\"type\":\"shortcut\",\"keys\":[\"Ctrl\",\"L\"]}},{{\"type\":\"text\",\"value\":\"https://mail.google.com\"}},{{\"type\":\"shortcut\",\"keys\":[\"Enter\"]}}],\"continue\":true,\"reason_to_stop\":\"need inbox screenshot to compose\"}}\n\
\n\
{step_section}{history_section}{language_section}{common_terms_section}{context_text}\n\
Spoken instruction: {transcript}\n\
JSON output:",
        step_section = step_section,
        history_section = history_section,
        language_section = language_section,
        common_terms_section = common_terms_section,
        context_text = context_text,
        transcript = transcript,
    )
}

/// Compact window-context formatter for the autonomous prompt.
fn compact_window_context(context: Option<&WindowContext>, image_attached: bool) -> String {
    let Some(c) = context else {
        return "No window context.".to_string();
    };
    let mut parts = vec![format!("App: {} | Title: {}", c.app_name, clip_prompt_text(&c.title, 80))];
    parts.push(format!("Cursor: ({},{}){}", c.cursor_x, c.cursor_y, if image_attached { " — see attached screenshot with red marker" } else { "" }));
    if let Some(ft) = &c.focused_text {
        if let Some(ctype) = &ft.control_type {
            parts.push(format!("Control: {}", clip_prompt_text(ctype, 40)));
        }
        let before = ft.text_before_cursor.as_deref().unwrap_or("");
        let selected = ft.selected_text.as_deref().unwrap_or("");
        let after = ft.text_after_cursor.as_deref().unwrap_or("");
        if !selected.is_empty() {
            parts.push(format!(
                "Field: {}<<<SELECTED:{}>>>{}",
                clip_prompt_text(tail_chars(before, 60), 60),
                clip_prompt_text(selected, 200),
                clip_prompt_text(head_chars(after, 60), 60)
            ));
        } else if !before.is_empty() || !after.is_empty() {
            parts.push(format!(
                "Field: {}<<<CURSOR>>>{}",
                clip_prompt_text(tail_chars(before, 80), 80),
                clip_prompt_text(head_chars(after, 80), 80)
            ));
        }
    }
    parts.join("\n")
}

fn response_needs_image(content: &str) -> bool {
    if content.contains("{{NEEDS_IMAGE}}") || content.contains("{NEEDS_IMAGE}") {
        return true;
    }
    serde_json::from_str::<serde_json::Value>(content.trim())
        .ok()
        .and_then(|value| value["needs_image"].as_bool())
        .unwrap_or(false)
}

fn clip_prompt_text(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.trim().to_string()
    } else {
        format!(
            "{}...",
            text.chars().take(max_chars).collect::<String>().trim_end()
        )
    }
}

fn tail_chars(text: &str, max_chars: usize) -> &str {
    let total = text.chars().count();
    if total <= max_chars {
        text
    } else {
        let skip = total - max_chars;
        let start = text
            .char_indices()
            .nth(skip)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        &text[start..]
    }
}

fn head_chars(text: &str, max_chars: usize) -> &str {
    if text.chars().count() <= max_chars {
        text
    } else {
        let end = text
            .char_indices()
            .nth(max_chars)
            .map(|(idx, _)| idx)
            .unwrap_or(text.len());
        &text[..end]
    }
}

fn format_window_context(context: Option<&WindowContext>, image_attached: bool) -> String {
    context
        .map(|c| {
            let focused = c
                .focused_text
                .as_ref()
                .map(|text| {
                    let mut parts = vec![format!(
                        "\nFocused element context from {}{}{}{}{}{}{}{}:",
                        text.source,
                        text.element_name
                            .as_ref()
                            .map(|name| format!("\nElement name: {name}"))
                            .unwrap_or_default(),
                        text.control_type
                            .as_ref()
                            .map(|kind| format!("\nControl type: {kind}"))
                            .unwrap_or_default(),
                        text.class_name
                            .as_ref()
                            .map(|c| format!("\nClass name: {c}"))
                            .unwrap_or_default(),
                        text.automation_id
                            .as_ref()
                            .map(|a| format!("\nAutomationId: {a}"))
                            .unwrap_or_default(),
                        text.parent_name
                            .as_ref()
                            .map(|p| format!("\nParent element name: {p}"))
                            .unwrap_or_default(),
                        text.parent_control_type
                            .as_ref()
                            .map(|p| format!("\nParent control type: {p}"))
                            .unwrap_or_default(),
                        text.element_bounds
                            .map(|b| format!(
                                "\nElement bounds: left={}, top={}, right={}, bottom={}",
                                b[0], b[1], b[2], b[3]
                            ))
                            .unwrap_or_default()
                    )];
                    if text.cursor_known {
                        parts.push("UIA caret/insertion position was available.".to_string());
                    } else {
                        parts.push("UIA caret position was not available; use the provided surrounding/full field text and mouse cursor coordinates.".to_string());
                    }

                    // Build a single visual line that shows EXACTLY what is already in the field
                    // and where the cursor / selection sits. This is the most important context
                    // for the model — the model must NOT re-emit any of this text; it is already
                    // typed.
                    let before = text.text_before_cursor.as_deref().unwrap_or("");
                    let selected = text.selected_text.as_deref().unwrap_or("");
                    let after = text.text_after_cursor.as_deref().unwrap_or("");
                    let local_before = if selected.is_empty() {
                        before
                    } else {
                        tail_chars(before, 120)
                    };
                    let local_after = if selected.is_empty() {
                        after
                    } else {
                        head_chars(after, 120)
                    };
                    let has_any = !before.is_empty() || !selected.is_empty() || !after.is_empty();
                    if has_any {
                        let visual = if !selected.is_empty() {
                            format!(
                                "{local_before}<<<SELECTED:{selected}>>>{local_after}"
                            )
                        } else {
                            format!("{before}<<<CURSOR>>>{after}")
                        };
                        parts.push(format!(
                            "Current field state (the text below is ALREADY typed in the field; do NOT re-type it):\n{visual}"
                        ));
                        if !selected.is_empty() {
                            parts.push(format!(
                                "Currently selected text (highlighted, will be replaced if you output text): {selected}"
                            ));
                        }
                        if !local_before.is_empty() {
                            parts.push(format!("Already-typed text before cursor: {local_before}"));
                        }
                        if !local_after.is_empty() {
                            parts.push(format!("Already-typed text after cursor: {local_after}"));
                        }
                    } else {
                        parts.push("Current field state: (empty — no text typed yet)".to_string());
                    }
                    if selected.is_empty() {
                        if let Some(full) = text.full_text.as_ref().filter(|s| !s.is_empty()) {
                            parts.push(format!(
                                "Focused field full text{}:\n{}",
                                if text.truncated { " (truncated)" } else { "" },
                                clip_prompt_text(full, 500)
                            ));
                        }
                    } else {
                        parts.push(
                            "Selection-focused context: selected text is the primary replacement target. Use only the nearby before/after snippets shown above for local grammar and spacing."
                                .to_string(),
                        );
                    }
                    parts.join("\n")
                })
                .unwrap_or_else(|| "\nNo UI Automation text context was captured.".to_string());
            let screenshot = c
                .cursor_screenshot
                .as_ref()
                .map(|image| {
                    if image_attached {
                        format!(
                        "\nAttached image: {}x{} screenshot centered near the cursor. The red marker shows the cursor/insertion area in the target app.",
                        image.width, image.height
                        )
                    } else {
                        "\nA cursor screenshot is available for a follow-up image request, but it is not attached in this pass.".to_string()
                    }
                })
                .unwrap_or_else(|| "\nNo cursor screenshot was captured.".to_string());
            format!(
                "Foreground window title: {}\nApplication: {}\nMouse cursor position: x={}, y={}{}{}",
                c.title, c.app_name, c.cursor_x, c.cursor_y, focused, screenshot
            )
        })
        .unwrap_or_else(|| "No foreground window context available.".to_string())
}
