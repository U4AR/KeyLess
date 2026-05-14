import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./styles.css";

type Action =
  | { type: "text"; value: string }
  | { type: "shortcut"; keys: string[] };

type Settings = {
  audio_chunk_ms: number;
  rolling_history_seconds: number;
  pre_roll_ms: number;
  trigger_hold_ms: number;
  right_click_trigger_enabled: boolean;
  movement_tolerance_px: number;
  vad_rms_threshold: number;
  vad_calibrated: boolean;
  calibration_prompt_enabled: boolean;
  shortcuts_enabled: boolean;
  context_enabled: boolean;
  dry_run: boolean;
  confirm_large_text_chars: number;
  confirm_close_shortcuts: boolean;
  kill_switch_enabled: boolean;
  injection_delay_ms: number;
  backend_url: string;
  microphone_device: string;
  scribe_keyterms: string;
  scribe_no_verbatim: boolean;
  online_model: string;
  log_retention_bytes: number;
  common_terms: string;
  spoken_languages: string;
  recent_context_enabled: boolean;
  recent_context_max_requests: number;
  recent_context_window_seconds: number;
  recent_context_max_items: number;
  thinking_handoff_enabled: boolean;
  thinking_handoff_min_chars: number;
  thinking_handoff_reasoning_budget: number;
  thinking_handoff_context_items: number;
};

type RecordingEntry = {
  id: number;
  ts: string;
  audio_duration_ms: number;
  audio_path: string;
  transcript: string;
  output: string;
  actions: Action[];
  transcription_ttft_ms?: number | null;
  interpretation_ttft_ms?: number | null;
  transcription_total_ms?: number | null;
  interpretation_total_ms?: number | null;
  context?: {
    title: string;
    app_name: string;
    focused_text?: {
      selected_text?: string | null;
      text_before_cursor?: string | null;
      text_after_cursor?: string | null;
      source?: string | null;
      control_type?: string | null;
    } | null;
  } | null;
};

type Snapshot = {
  status: string;
  hook_running: boolean;
  audio_running: boolean;
  paused: boolean;
  model_status: string;
  current_window?: {
    title: string;
    app_name: string;
    cursor_x: number;
    cursor_y: number;
    focused_text?: {
      source: string;
      element_name?: string | null;
      control_type?: string | null;
      class_name?: string | null;
      automation_id?: string | null;
      parent_name?: string | null;
      parent_class?: string | null;
      parent_control_type?: string | null;
      text_before_cursor?: string | null;
      selected_text?: string | null;
      text_after_cursor?: string | null;
      full_text?: string | null;
      truncated: boolean;
      cursor_known: boolean;
      element_bounds?: [number, number, number, number] | null;
    } | null;
    cursor_screenshot?: {
      png_base64: string;
      width: number;
      height: number;
      cursor_x: number;
      cursor_y: number;
    } | null;
  } | null;
  transcript: string;
  parsed_actions: Action[];
  pending_confirmation: boolean;
  pending_text: string;
  logs: { ts: string; level: string; message: string }[];
  request_logs: {
    ts: string;
    stage: string;
    ok: boolean;
    transcript: string;
    output: string;
    ttft_ms?: number | null;
    tokens_per_second?: number | null;
    total_ms?: number | null;
  }[];
  model_inputs: {
    ts: string;
    stage: string;
    endpoint: string;
    prompt: string;
    reasoning_mode?: string | null;
    reasoning_budget?: number | null;
    context?: Snapshot["current_window"];
    audio_path?: string | null;
    audio_duration_ms?: number | null;
    audio_format?: string | null;
    output?: string | null;
    output_ts?: string | null;
    output_ok?: boolean | null;
  }[];
  recordings: RecordingEntry[];
  settings: Settings;
};

type GpuDevice = {
  id: string;
  name: string;
  backend: string;
  memory_total_mb?: number | null;
  memory_free_mb?: number | null;
};

type AudioInputDevice = {
  id: string;
  name: string;
  is_default: boolean;
};

type OverlayState = {
  state: string;
  text: string;
  transcript?: string;
  pending_text?: string;
};

const app = document.querySelector<HTMLDivElement>("#app")!;
const isOverlay = new URLSearchParams(window.location.search).has("overlay");
if (isOverlay) {
  document.documentElement.classList.add("overlay-document");
  document.body.classList.add("overlay-document");
}

let snapshot: Snapshot | null = null;
let activeTab: "main" | "diagnostics" | "settings" = "main";
let overlay = false;
let transcriptToast = "";
let transcriptTimer: number | undefined;
let overlayState: OverlayState = { state: "idle", text: "" };
let parserInput = '{{Ctrl+C}}';
let pendingNegativeId: number | null = null;
let feedbackToast = "";
let feedbackToastTimer: number | undefined;
let microphones: AudioInputDevice[] = [];

function statusClass(status: string) {
  if (status === "ready") return "ok";
  if (["listening", "processing", "injecting", "confirm", "paused", "interpreting", "specialized-agent"].includes(status)) return "busy";
  if (["blocked", "error", "aborted"].includes(status)) return "bad";
  return "";
}

function stageLabel(stage: string) {
  if (stage === "interpretation-thinking") return "specialized agent";
  return stage;
}

function esc(value: string) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function actionLabel(action: Action) {
  if (action.type === "text") return `Text: ${action.value}`;
  return `Shortcut: ${action.keys.join("+")}`;
}

function stripBase64(obj: unknown): unknown {
  if (typeof obj !== "object" || obj === null) return obj;
  if (Array.isArray(obj)) return obj.map(stripBase64);
  const result: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(obj as Record<string, unknown>)) {
    result[k] = k === "png_base64" ? "[image — see preview above]" : stripBase64(v);
  }
  return result;
}

function showFeedbackToast(msg: string) {
  feedbackToast = msg;
  if (feedbackToastTimer) window.clearTimeout(feedbackToastTimer);
  feedbackToastTimer = window.setTimeout(() => {
    feedbackToast = "";
    render();
  }, 2000);
  render();
}

function render() {
  if (isOverlay) {
    renderOverlay();
    return;
  }
  const s = snapshot;
  app.innerHTML = `
    <main class="shell">
      <section class="topbar">
        <div>
          <div class="eyebrow">Online Voice Keyboard</div>
          <h1>Voice Keyboard</h1>
        </div>
        <div class="status-pill ${s ? statusClass(s.status) : ""}">
          <span></span>${s?.status ?? "starting"}
        </div>
      </section>

      <nav class="tabs">
        ${tabButton("main", "Main")}
        ${tabButton("diagnostics", "Diagnostics")}
        ${tabButton("settings", "Settings")}
      </nav>

      ${s ? renderTab(s) : `<section class="panel">Loading backend state...</section>`}
      ${s && shouldShowCalibration(s) ? calibrationPrompt(s) : ""}
    </main>
  `;
  bind();
}

function renderOverlay() {
  const title =
    overlayState.state === "recording" ? "Recording" :
    overlayState.state === "processing" ? "Processing" :
    overlayState.state === "transcript" ? "Transcript" :
    overlayState.state === "injecting" ? "Injecting" :
    overlayState.state === "done" ? "Done" :
    overlayState.state === "confirm" ? "Confirm" :
    overlayState.state === "blocked" ? "Blocked" :
    overlayState.state === "autonomous-arming" ? "Agent mode arming" :
    overlayState.state === "autonomous-disarming" ? "Cancelling" :
    overlayState.state === "error" ? "Error" : "Voice Keyboard";
  const detail =
    overlayState.text ||
    (overlayState.state === "recording" ? "Release mouse to transcribe" :
    overlayState.state === "processing" ? "Listening ended. Local model is thinking." :
    overlayState.state === "injecting" ? "Sending actions to the active app." :
    overlayState.state === "autonomous-arming" ? "Keep circling clockwise to unlock the agent" :
    overlayState.state === "autonomous-disarming" ? "Counter-clockwise circle will cancel" :
    "Ready");
  if (overlayState.state === "confirm") {
    app.innerHTML = `
      <main class="overlay-shell confirm-overlay">
        <div class="overlay-editor">
          <div class="overlay-editor-head">
            <div>
              <strong>Confirm insert</strong>
              <p>${esc(detail)}</p>
            </div>
          </div>
          <label>
            <span>Transcript</span>
            <input readonly value="${esc(overlayState.transcript || "")}" />
          </label>
          <label>
            <span>Edit before adding</span>
            <textarea id="overlay-pending-text">${esc(overlayState.pending_text || "")}</textarea>
          </label>
          <div class="overlay-editor-actions">
            <button class="secondary" data-overlay-cmd="deny">No</button>
            <button data-overlay-cmd="confirm-text">Yes</button>
          </div>
        </div>
      </main>
    `;
    bindOverlay();
    return;
  }
  app.innerHTML = `
    <main class="overlay-shell ${esc(overlayState.state)}">
      <div class="overlay-glass">
        <div class="orb"><span></span></div>
        <div class="overlay-copy">
          <strong>${esc(title)}</strong>
          <p>${esc(detail)}</p>
        </div>
      </div>
    </main>
  `;
  bindOverlay();
}

function shouldShowCalibration(s: Snapshot) {
  return s.settings.calibration_prompt_enabled && !s.settings.vad_calibrated;
}

function calibrationPrompt(s: Snapshot) {
  return `
    <section class="calibration">
      <div>
        <strong>Calibrate microphone sensitivity</strong>
        <p>Stay quiet for three seconds, then calibrate. Current VAD threshold: ${s.settings.vad_rms_threshold.toFixed(4)}</p>
      </div>
      <div class="row">
        <button data-cmd="calibrate-audio">Calibrate</button>
        <button class="secondary" data-cmd="skip-calibration">Not now</button>
      </div>
    </section>
  `;
}

function tabButton(tab: typeof activeTab, label: string) {
  return `<button class="tab ${activeTab === tab ? "active" : ""}" data-tab="${tab}">${label}</button>`;
}

function focusedTextContext(win: NonNullable<Snapshot["current_window"]>) {
  const text = win.focused_text;
  if (!text) return "";
  const bounds = text.element_bounds
    ? `Bounds: ${text.element_bounds[0]}, ${text.element_bounds[1]} - ${text.element_bounds[2]}, ${text.element_bounds[3]}`
    : "";
  return `
    <div class="focused-context">
      <b>Focused text context</b>
      <small>${esc(text.source)}${text.control_type ? ` · ${esc(text.control_type)}` : ""}${text.cursor_known ? " · caret known" : " · caret unknown"}${bounds ? ` · ${esc(bounds)}` : ""}</small>
      ${text.element_name ? `<small>Element: ${esc(text.element_name)}</small>` : ""}
      ${text.text_before_cursor ? `<label>Before cursor</label><pre>${esc(text.text_before_cursor)}</pre>` : ""}
      ${text.selected_text ? `<label>Selected</label><pre>${esc(text.selected_text)}</pre>` : ""}
      ${text.text_after_cursor ? `<label>After cursor</label><pre>${esc(text.text_after_cursor)}</pre>` : ""}
      ${text.full_text ? `<label>Focused text${text.truncated ? " (truncated)" : ""}</label><pre>${esc(text.full_text)}</pre>` : ""}
    </div>
  `;
}

function renderTab(s: Snapshot) {
  if (activeTab === "diagnostics") return diagnostics(s);
  if (activeTab === "settings") return settingsView(s);
  return mainView(s);
}

function mainView(s: Snapshot) {
  const win = s.current_window;
  const specializedActive = s.status === "specialized-agent";
  return `
    ${s.pending_confirmation ? `
      <section class="confirm">
        <div>
          <strong>Confirmation required</strong>
          <p>Review the parsed actions before injection.</p>
        </div>
        <div class="row">
          <button data-cmd="confirm">Inject</button>
          <button class="secondary" data-cmd="deny">Deny</button>
        </div>
      </section>
    ` : ""}
    <section class="grid">
      <div class="panel main-panel">
        <div class="toolbar">
          <button data-cmd="start">Start hook</button>
          <button class="secondary" data-cmd="stop">Stop hook</button>
          <button class="secondary" data-cmd="${s.paused ? "resume" : "pause"}">${s.paused ? "Resume" : "Pause"}</button>
          <button class="secondary" data-cmd="calibrate-audio">Calibrate mic</button>
          <button class="secondary" data-cmd="context">Snapshot context</button>
          <button class="danger" data-cmd="abort">Abort injection</button>
          <button class="danger" data-cmd="exit-app">Stop app</button>
        </div>
        <div class="info-grid">
          <div><span>Audio</span><strong>${s.audio_running ? "running" : "stopped"}</strong></div>
          <div><span>Hook</span><strong>${s.hook_running ? "enabled" : "disabled"}</strong></div>
          <div><span>Model</span><strong>${esc(s.model_status)}</strong></div>
          <div><span>Paused</span><strong>${s.paused ? "yes" : "no"}</strong></div>
        </div>
        ${specializedActive ? `
          <section class="confirm" style="margin-top:12px">
            <div>
              <strong>Specialized agent active</strong>
              <p>Passing the current rewrite or translation task to the slower reasoning path.</p>
            </div>
          </section>
        ` : ""}
        <h2>Current Window</h2>
        <div class="window-box">
          <strong>${esc(win?.app_name ?? "unknown")}</strong>
          <span>${esc(win?.title ?? "No foreground context captured")}</span>
          <small>${win ? `Mouse cursor x=${win.cursor_x}, y=${win.cursor_y}` : ""}</small>
          ${win ? focusedTextContext(win) : ""}
          ${win?.cursor_screenshot ? `
            <div class="cursor-context">
              <b>Cursor context screenshot</b>
              <small>Red marker: cursor area inside the captured app context</small>
              <img
                alt="Cursor-centered context screenshot"
                width="${win.cursor_screenshot.width}"
                height="${win.cursor_screenshot.height}"
                src="data:image/png;base64,${win.cursor_screenshot.png_base64}"
              />
            </div>
          ` : ""}
        </div>
        <h2>Transcript</h2>
        <pre class="output">${esc(s.transcript || "No transcript yet")}</pre>
        <h2>Parsed Action Preview</h2>
        <div class="actions">
          ${s.parsed_actions.length
            ? s.parsed_actions.map((a) => `<div>${esc(actionLabel(a))}</div>`).join("")
            : `<div class="muted">No parsed actions yet</div>`}
        </div>
        <h2>Previous Recordings</h2>
        ${recordingsTable(s)}
        <h2>Recent Requests</h2>
        ${requestTable(s)}
      </div>
      <div class="panel log-panel">
        <h2>Live Log</h2>
        ${logs(s)}
      </div>
    </section>
  `;
}

function diagnostics(s: Snapshot) {
  return `
    <section class="grid">
      <div class="panel">
        <h2>System Status</h2>
        <div class="info-grid diagnostics">
          <div><span>Runtime</span><strong>${esc(s.status)}</strong></div>
          <div><span>Audio</span><strong>${s.audio_running ? "streaming" : "stopped"}</strong></div>
          <div><span>Backend</span><strong>${esc(s.model_status)}</strong></div>
          <div><span>Trigger</span><strong>${s.paused ? "paused" : s.hook_running ? "enabled" : "disabled"}</strong></div>
        </div>
        <div class="toolbar stacked">
          <button data-cmd="test-audio">Test audio input</button>
          <button data-cmd="test-model">Test backend response</button>
          <button data-cmd="test-injection">Test injection dry-run</button>
          <button data-cmd="calibrate-audio">Calibrate mic sensitivity</button>
          <button class="secondary" data-cmd="refresh-microphones">Refresh microphones</button>
        </div>
        <label class="field">
          <span>Parser input</span>
          <input id="parser-input" value="${esc(parserInput)}" />
        </label>
        <button data-cmd="test-parser">Test parsing</button>
        <h2>Previous Recordings</h2>
        <div class="toolbar">
          <button class="secondary" data-cmd="open-dataset-folder">Open dataset folder</button>
          ${feedbackToast ? `<span class="feedback-toast">${esc(feedbackToast)}</span>` : ""}
        </div>
        ${recordingsTable(s)}
        <h2>Exact Model Inputs</h2>
        ${modelInputs(s)}
        <h2>Recent Model Requests</h2>
        ${requestTable(s)}
      </div>
      <div class="panel log-panel">
        <h2>Diagnostics Log</h2>
        ${logs(s)}
      </div>
    </section>
  `;
}

function recordingsTable(s: Snapshot) {
  if (!s.recordings.length) {
    return `<div class="muted">No completed recordings yet</div>`;
  }
  return `
    <div class="recording-table">
      <div class="recording-row head">
        <span>Time</span><span>Audio</span><span>Trans TTFT</span><span>Interp TTFT</span><span>Transcript</span><span>Actions</span><span>Audio</span><span>Dataset</span>
      </div>
      ${s.recordings.slice(0, 8).map((r) => `
        <div class="recording-row">
          <span>${new Date(r.ts).toLocaleTimeString()}</span>
          <span>${formatDuration(r.audio_duration_ms)}</span>
          <span>${formatMs(r.transcription_ttft_ms)}</span>
          <span>${formatMs(r.interpretation_ttft_ms)}</span>
          <span>${esc(r.transcript).slice(0, 220)}</span>
          <span>${esc(r.actions.map(actionLabel).join("; ")).slice(0, 140)}</span>
          <span><button class="mini" data-play-recording="${r.id}">Play</button></span>
          <span class="dataset-btns">
            <button class="mini pos" data-save-correct="${r.id}" title="Save as correct example">+</button>
            <button class="mini neg" data-save-wrong="${r.id}" title="Save as wrong example">−</button>
          </span>
        </div>
        ${r.context ? (() => {
          const ft = r.context.focused_text;
          const before = ft?.text_before_cursor ?? "";
          const after = ft?.text_after_cursor ?? "";
          const sel = ft?.selected_text ?? "";
          const hasSelection = !!sel;
          const hasField = !!(before || after || sel);
          return `
            <div class="recording-ctx">
              <div class="ctx-line">
                <span class="ctx-tag">${esc(r.context.app_name)}</span>
                ${hasSelection
                  ? `<span class="ctx-sel-badge"><span class="ctx-sel-label">SELECTED</span><span class="ctx-selected-text">${esc(sel.slice(0, 200))}</span></span>`
                  : `<span class="ctx-cursor-badge">no selection</span>`}
              </div>
              <div class="ctx-line ctx-fieldstate">
                <span class="ctx-cursor-label">field:</span>
                ${hasField
                  ? `<code class="ctx-content"><span class="ctx-before">${esc(before.slice(-80))}</span>${hasSelection ? `<mark class="ctx-sel-inline">${esc(sel.slice(0, 80))}</mark>` : `<span class="ctx-cursor">┃</span>`}<span class="ctx-after">${esc(after.slice(0, 80))}</span></code>`
                  : `<code class="ctx-content ctx-empty">(empty)</code>`}
              </div>
            </div>
          `;
        })() : ""}
        ${pendingNegativeId === r.id ? `
          <div class="recording-row negative-input-row">
            <span class="negative-input-cell">
              <label>Expected output:</label>
              <input id="expected-answer-${r.id}" type="text" placeholder="type the correct output…" />
              <button class="mini" data-save-wrong-confirm="${r.id}">Save</button>
              <button class="mini secondary" data-save-cancel>Cancel</button>
            </span>
          </div>
        ` : ""}
      `).join("")}
    </div>
  `;
}

function requestTable(s: Snapshot) {
  if (!s.request_logs.length) {
    return `<div class="muted">No model requests yet</div>`;
  }
  return `
    <div class="request-table">
      <div class="request-row head">
        <span>Time</span><span>Stage</span><span>TTFT</span><span>Tok/s</span><span>Transcript / Output</span>
      </div>
      ${s.request_logs.slice(0, 12).map((r) => `
        <div class="request-row ${r.ok ? "ok" : "bad"}">
          <span>${new Date(r.ts).toLocaleTimeString()}</span>
          <span>${esc(stageLabel(r.stage))}</span>
          <span>${formatMs(r.ttft_ms)}</span>
          <span>${formatNumber(r.tokens_per_second)}</span>
          <span>${esc((r.transcript || r.output).slice(0, 180))}</span>
        </div>
      `).join("")}
    </div>
  `;
}

function modelInputs(s: Snapshot) {
  if (!s.model_inputs.length) {
    return `<div class="muted">No captured model inputs yet</div>`;
  }
  return `
    <div class="model-inputs">
      ${s.model_inputs.slice(0, 4).map((input, i) => `
        <details class="model-input" ${i === 0 ? "open" : ""}>
          <summary>
            <span>${new Date(input.ts).toLocaleTimeString()}</span>
            <strong>${esc(stageLabel(input.stage))}</strong>
            <small>${esc(input.audio_format || "text")}${input.audio_duration_ms ? ` · ${formatDuration(input.audio_duration_ms)}` : ""}${input.reasoning_mode ? ` · reasoning ${esc(input.reasoning_mode)}${typeof input.reasoning_budget === "number" ? ` (${input.reasoning_budget})` : ""}` : ""}</small>
          </summary>
          ${input.context ? `
            <div class="context-summary">
              <div class="ctx-row"><span>Window</span><strong>${esc(input.context.app_name)} — ${esc(input.context.title)}</strong></div>
              ${input.context.focused_text?.selected_text ? `<div class="ctx-row ctx-selected"><span>Selected text</span><strong>${esc(input.context.focused_text.selected_text)}</strong></div>` : ""}
              ${input.context.focused_text?.text_before_cursor ? `<div class="ctx-row"><span>Before cursor</span><code>${esc(input.context.focused_text.text_before_cursor.slice(-120))}</code></div>` : ""}
              ${input.context.focused_text?.text_after_cursor ? `<div class="ctx-row"><span>After cursor</span><code>${esc(input.context.focused_text.text_after_cursor.slice(0, 80))}</code></div>` : ""}
              ${input.context.focused_text?.source ? `<div class="ctx-row"><span>Source</span><span>${esc(input.context.focused_text.source)}${input.context.focused_text.control_type ? " · " + esc(input.context.focused_text.control_type) : ""}${input.context.focused_text.class_name ? " · " + esc(input.context.focused_text.class_name) : ""}</span></div>` : ""}
              ${input.context.focused_text?.automation_id ? `<div class="ctx-row"><span>AutomationId</span><span>${esc(input.context.focused_text.automation_id)}</span></div>` : ""}
              ${input.context.focused_text?.parent_name || input.context.focused_text?.parent_control_type ? `<div class="ctx-row"><span>Parent</span><span>${esc(input.context.focused_text?.parent_name ?? "")}${input.context.focused_text?.parent_control_type ? " · " + esc(input.context.focused_text.parent_control_type) : ""}</span></div>` : ""}
            </div>
          ` : `<div class="muted" style="font-size:12px;padding:4px 0">No window context captured</div>`}
          <label>Endpoint</label>
          <pre>${esc(input.endpoint)}</pre>
          ${input.reasoning_mode ? `<label>Reasoning</label><pre>${esc(input.reasoning_mode)}${typeof input.reasoning_budget === "number" ? ` (budget ${input.reasoning_budget})` : ""}</pre>` : ""}
          ${input.audio_path ? `<label>Audio input</label><pre>${esc(input.audio_path)}</pre>` : ""}
          <label>Prompt sent</label>
          <pre>${esc(input.prompt)}</pre>
          <label>Model output${input.output_ok === false ? " (error)" : ""}${input.output_ts ? ` · ${new Date(input.output_ts).toLocaleTimeString()}` : ""}</label>
          <pre class="${input.output_ok === false ? "output bad" : "output"}">${input.output != null ? esc(input.output) : '<span class="muted">(awaiting model response…)</span>'}</pre>
          ${input.context ? `
            <details class="ctx-json-toggle">
              <summary>Full context JSON</summary>
              <pre class="selectable">${esc(JSON.stringify(stripBase64(input.context), null, 2))}</pre>
            </details>
          ` : ""}
          ${input.context?.cursor_screenshot ? `
            <label>Image sent to model</label>
            <img
              class="model-input-image"
              alt="Cursor context image"
              width="${input.context.cursor_screenshot.width}"
              height="${input.context.cursor_screenshot.height}"
              src="data:image/png;base64,${input.context.cursor_screenshot.png_base64}"
            />
          ` : ""}
        </details>
      `).join("")}
    </div>
  `;
}

function formatMs(value?: number | null) {
  return typeof value === "number" ? `${value.toFixed(0)} ms` : "-";
}

function formatDuration(valueMs: number) {
  if (valueMs < 1000) return `${valueMs} ms`;
  return `${(valueMs / 1000).toFixed(1)} s`;
}

function formatNumber(value?: number | null) {
  return typeof value === "number" ? value.toFixed(1) : "-";
}

function settingsView(s: Snapshot) {
  const fields: Array<[keyof Settings, string, string]> = [
    ["trigger_hold_ms", "Trigger hold ms", "number"],
    ["movement_tolerance_px", "Movement tolerance px", "number"],
    ["pre_roll_ms", "Audio pre-roll ms", "number"],
    ["rolling_history_seconds", "Rolling history seconds", "number"],
    ["vad_rms_threshold", "VAD RMS threshold", "number"],
    ["confirm_large_text_chars", "Confirm text length", "number"],
    ["injection_delay_ms", "Injection delay ms", "number"],
    ["spoken_languages", "Spoken languages", "text"],
    ["recent_context_max_requests", "Recent context request count", "number"],
    ["recent_context_window_seconds", "Recent context window sec", "number"],
    ["recent_context_max_items", "Recent context item cap", "number"],
    ["thinking_handoff_min_chars", "Thinking handoff min chars", "number"],
    ["thinking_handoff_reasoning_budget", "Thinking reasoning budget", "number"],
    ["thinking_handoff_context_items", "Thinking context items", "number"],
    ["backend_url", "Backend URL", "text"],
    ["online_model", "OpenRouter model override", "text"]
  ];
  const toggles: Array<[keyof Settings, string]> = [
    ["right_click_trigger_enabled", "Right-click hold trigger"],
    ["shortcuts_enabled", "Enable shortcuts"],
    ["context_enabled", "Context awareness"],
    ["calibration_prompt_enabled", "Show calibration prompt"],
    ["dry_run", "Dry-run mode"],
    ["recent_context_enabled", "Recent context"],
    ["thinking_handoff_enabled", "Thinking handoff"],
    ["scribe_no_verbatim", "Scribe no verbatim"],
    ["confirm_close_shortcuts", "Confirm close shortcuts"],
    ["kill_switch_enabled", "Kill switch"]
  ];

  return `
    <section class="panel settings">
      <h2>Settings</h2>
      ${microphoneSelect(s)}
      <div class="settings-grid">
        ${fields
          .map(([key, label, type]) => `
            <label class="field">
              <span>${label}</span>
              <input data-setting="${String(key)}" type="${type}" step="any" value="${esc(String(s.settings[key]))}" />
            </label>
          `)
          .join("")}
      </div>
      <div class="toggle-grid">
        ${toggles
          .map(([key, label]) => `
            <label class="toggle">
              <input data-setting="${String(key)}" type="checkbox" ${s.settings[key] ? "checked" : ""} />
              <span>${label}</span>
            </label>
          `)
          .join("")}
      </div>
      <label class="field common-terms-field">
        <span>Common terms (added to prompt)</span>
        <textarea data-setting="common_terms" rows="4" placeholder="e.g. My email is jane.doe@example.com&#10;Company: Acme Corp&#10;Phone: +1-555-0100">${esc(s.settings.common_terms ?? "")}</textarea>
      </label>
      <label class="field common-terms-field">
        <span>Scribe keyterms (comma or newline separated, up to 50)</span>
        <textarea data-setting="scribe_keyterms" rows="3" placeholder="Names, products, acronyms">${esc(s.settings.scribe_keyterms ?? "")}</textarea>
      </label>
      <button data-cmd="save-settings">Save settings</button>
    </section>
  `;
}

function microphoneSelect(s: Snapshot) {
  const selected = s.settings.microphone_device || "";
  const options = [
    `<option value="">System default</option>`,
    ...microphones.map((device) => {
      const label = `${device.name}${device.is_default ? " (default)" : ""}`;
      return `<option value="${esc(device.id)}" ${selected === device.id ? "selected" : ""}>${esc(label)}</option>`;
    })
  ].join("");
  return `
    <div class="model-setup">
      <div class="setup-head">
        <div>
          <strong>Microphone</strong>
          <span>${esc(selected || "System default")}</span>
        </div>
        <button class="secondary" data-cmd="refresh-microphones">Refresh</button>
      </div>
      <label class="field">
        <span>Input device</span>
        <select data-setting="microphone_device">${options}</select>
      </label>
    </div>
  `;
}

function logs(s: Snapshot) {
  return `
    <div class="logs">
      ${s.logs.length
        ? s.logs.map((l) => `
          <div class="log ${esc(l.level)}">
            <time>${new Date(l.ts).toLocaleTimeString()}</time>
            <strong>${esc(l.level)}</strong>
            <span>${esc(l.message)}</span>
          </div>
        `).join("")
        : `<div class="muted">No log entries yet</div>`}
    </div>
  `;
}

function bind() {
  document.querySelectorAll<HTMLButtonElement>("[data-tab]").forEach((btn) => {
    btn.addEventListener("click", () => {
      activeTab = btn.dataset.tab as typeof activeTab;
      render();
    });
  });
  document.querySelectorAll<HTMLButtonElement>("[data-cmd]").forEach((btn) => {
    btn.addEventListener("click", () => runCommand(btn.dataset.cmd!));
  });
  document.querySelectorAll<HTMLButtonElement>("[data-play-recording]").forEach((btn) => {
    btn.addEventListener("click", () => playRecording(Number(btn.dataset.playRecording)));
  });
  document.querySelectorAll<HTMLButtonElement>("[data-save-correct]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const id = Number(btn.dataset.saveCorrect);
      try {
        snapshot = await invoke("save_feedback_example", { correct: true, recordingId: id, expectedOutput: null });
        showFeedbackToast("Saved as correct example");
      } catch (error) { alert(String(error)); }
    });
  });
  document.querySelectorAll<HTMLButtonElement>("[data-save-wrong]").forEach((btn) => {
    btn.addEventListener("click", () => {
      pendingNegativeId = Number(btn.dataset.saveWrong);
      render();
    });
  });
  document.querySelectorAll<HTMLButtonElement>("[data-save-wrong-confirm]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const id = Number(btn.dataset.saveWrongConfirm);
      const expected = (document.getElementById(`expected-answer-${id}`) as HTMLInputElement | null)?.value ?? "";
      pendingNegativeId = null;
      try {
        snapshot = await invoke("save_feedback_example", { correct: false, recordingId: id, expectedOutput: expected || null });
        showFeedbackToast("Saved as wrong example");
      } catch (error) { alert(String(error)); }
    });
  });
  document.querySelectorAll<HTMLButtonElement>("[data-save-cancel]").forEach((btn) => {
    btn.addEventListener("click", () => {
      pendingNegativeId = null;
      render();
    });
  });
}

function bindOverlay() {
  document.querySelectorAll<HTMLButtonElement>("[data-overlay-cmd]").forEach((btn) => {
    btn.addEventListener("click", () => runOverlayCommand(btn.dataset.overlayCmd!));
  });
}

async function playRecording(id: number) {
  try {
    snapshot = await invoke("play_recording", { id });
    render();
  } catch (error) {
    console.error(error);
    alert(String(error));
  }
}

async function runCommand(cmd: string) {
  try {
    let next: Snapshot | null = null;
    if (cmd === "start") next = await invoke("start_hook");
    if (cmd === "stop") next = await invoke("stop_hook");
    if (cmd === "pause") next = await invoke("set_paused", { paused: true });
    if (cmd === "resume") next = await invoke("set_paused", { paused: false });
    if (cmd === "exit-app") {
      await invoke("shutdown_app");
      return;
    }
    if (cmd === "context") next = await invoke("snapshot_context");
    if (cmd === "abort") next = await invoke("abort_injection");
    if (cmd === "confirm") next = await invoke("confirm_pending");
    if (cmd === "deny") next = await invoke("deny_pending");
    if (cmd === "calibrate-audio") next = await invoke("calibrate_audio");
    if (cmd === "skip-calibration") next = await invoke("skip_calibration");
    if (cmd === "test-audio") next = await invoke("test_audio");
    if (cmd === "test-model") next = await invoke("test_model");
    if (cmd === "test-injection") next = await invoke("test_injection");
    if (cmd === "open-dataset-folder") { await invoke("open_dataset_folder"); return; }
    if (cmd === "refresh-microphones") {
      await refreshMicrophones();
      next = await invoke("refresh_microphones");
    }
    if (cmd === "test-parser") {
      parserInput = document.querySelector<HTMLInputElement>("#parser-input")?.value ?? parserInput;
      next = await invoke("test_parsing", { input: parserInput });
    }
    if (cmd === "save-settings" && snapshot) {
      next = await invoke("save_settings_cmd", { settings: collectSettings(snapshot.settings) });
    }
    if (next) {
      snapshot = next;
      render();
    }
  } catch (error) {
    console.error(error);
    alert(String(error));
  }
}

async function refreshMicrophones() {
  try {
    microphones = await invoke<AudioInputDevice[]>("list_microphones");
  } catch (error) {
    console.error(error);
    microphones = [];
  }
  render();
}

async function runOverlayCommand(cmd: string) {
  try {
    if (cmd === "deny") {
      snapshot = await invoke("deny_pending");
    }
    if (cmd === "confirm-text") {
      const text = document.querySelector<HTMLTextAreaElement>("#overlay-pending-text")?.value ?? "";
      snapshot = await invoke("confirm_pending_text", { text });
    }
    render();
  } catch (error) {
    console.error(error);
  }
}

function collectSettings(base: Settings): Settings {
  const next: Settings = { ...base };
  document.querySelectorAll("[data-setting]").forEach((el) => {
    const input = el as HTMLInputElement;
    const key = input.dataset.setting as keyof Settings;
    const old = next[key];
    const value =
      input.type === "checkbox"
        ? input.checked
        : typeof old === "number"
          ? Number(input.value)
          : input.value;
    (next as Record<string, unknown>)[key] = value;
  });
  return next;
}

async function boot() {
  if (isOverlay) {
    snapshot = await invoke("get_status");
    renderOverlay();
    await listen<OverlayState>("overlay-state", (event) => {
      overlayState = event.payload;
      renderOverlay();
    });
    await listen<Snapshot>("status", (event) => {
      snapshot = event.payload;
    });
    return;
  }
  snapshot = await invoke("get_status");
  await refreshMicrophones();
  render();
  await listen<Snapshot>("status", (event) => {
    snapshot = event.payload;
    // Don't rebuild while user is editing — destroys focus mid-edit
    if (activeTab === "settings") return;
    if (pendingNegativeId !== null) return;
    render();
  });
  await listen<boolean>("recording-overlay", (event) => {
    overlay = event.payload;
    render();
  });
  await listen<string>("transcript-popup", (event) => {
    transcriptToast = event.payload;
    if (transcriptTimer) window.clearTimeout(transcriptTimer);
    transcriptTimer = window.setTimeout(() => {
      transcriptToast = "";
      render();
    }, 5200);
    render();
  });
}

boot().catch((error) => {
  app.innerHTML = `<main class="shell"><section class="panel">Failed to start UI: ${esc(String(error))}</section></main>`;
});
