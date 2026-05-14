# KeyLess — Online Voice Keyboard

> **Feedback wanted.** This is an early prototype running on a free-tier hosted backend.
> Before I sink more time into it, I want to know if it's worth continuing.
> If you tried it (or just have thoughts on the idea), please
> [open a discussion](https://github.com/U4AR/KeyLess/discussions) or
> [comment on the feedback issue](https://github.com/U4AR/KeyLess/issues).
> A 👍 reaction or a ⭐ on the repo counts as a vote too.

A push-to-talk voice keyboard for Windows. Hold a trigger, speak, and the transcript is
either typed into the focused app or parsed into keyboard shortcuts. Context-aware: it
can see the focused window, the text around your cursor, and a small screenshot of where
you're pointing, so commands like *"replace the selection with..."* or *"fix the typo
before the cursor"* work.

Built with Tauri 2 (Rust backend, TypeScript/Vite frontend). The speech and language
models run on a hosted backend so the local install stays small.

## Status

**Experimental.** Single-developer prototype. The backend URL is hardcoded to a free
service — it works today but I haven't committed to keeping it up. Expect rough edges,
breakages, and no install wizard yet.

## What it does

- **Push-to-talk trigger** — hold a mouse button (or configured gesture), speak, release.
- **Direct text injection** — transcript is typed into whatever app has focus.
- **Shortcut parsing** — say *"copy that"* and it sends `Ctrl+C` instead of typing.
- **Context awareness** — focused-window title, app name, text before/after cursor,
  selected text, and a small cursor-area screenshot are sent with the prompt.
- **Confirmation for risky actions** — long text or destructive shortcuts prompt first.
- **Dataset capture** — every recording is saved locally; thumbs-up / thumbs-down each
  one to build a correction dataset.
- **Diagnostics panel** — see exactly what was sent to the model, TTFT, tokens/sec.

## Running it

Requires Rust, Node 18+, and the Tauri 2 prerequisites for Windows.

```bash
npm install
npm run tauri:dev      # dev build with hot reload
npm run tauri:build    # production .exe + installer
```

The default backend URL is baked into settings; you can override it from the **Settings**
tab if you want to point at your own.

## What I want to know

1. Is the **push-to-talk + context-aware** combo actually useful, or is plain dictation enough?
2. Would you trust an app that can type and send shortcuts into any focused window?
3. What's the one feature whose absence would stop you from using this daily?

Drop answers in [Discussions](https://github.com/U4AR/KeyLess/discussions) or open an issue.
Even a one-line "yes / no / why" helps me decide where to take it next.

## License

Not yet licensed — treat as source-available, all rights reserved, until I pick one.
