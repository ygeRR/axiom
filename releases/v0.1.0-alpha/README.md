<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="crates/axiom-ui/public/axiom-logo-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="crates/axiom-ui/public/axiom-logo-light.png">
    <img alt="Axiom — No cloud. Just sky" src="crates/axiom-ui/public/axiom-logo-light.png" width="320">
  </picture>
</p>

<h1 align="center">Axiom — Pure-Rust Self-Contained Email Intelligence Platform</h1>

<p align="center">
  <a href="https://www.apache.org/licenses/LICENSE-2.0"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License: Apache 2.0"></a>
  <img src="https://img.shields.io/badge/Rust-100%25_Pure_Rust-orange.svg" alt="100% Pure Rust">
  <img src="https://img.shields.io/badge/Runtime-Single_Binary_%7C_Zero_Containers-brightgreen.svg" alt="Single Binary, Zero Containers">
</p>

Axiom is a local-first, 100% pure-Rust personal email intelligence, project memory, hybrid RAG, and document forensics platform built as a **single self-contained executable** (`Axum 0.8` + bundled `SQLite` + embedded `Leptos 0.8` WebAssembly SPA) with zero containers, zero Node.js/Python runtimes, zero external databases, and zero `aws-lc` dependencies.

---

## Key Capabilities

### Projects, Living Workstreams & Project Skills *(Opt-In)*
Instead of treating every reply in a long email chain as a disconnected duplicate task, Axiom can organize related threads by topic and learn how you work — while keeping classic `My Day` + `Inbox` completely untouched if you choose not to enable Projects:
- **Projects, Deliverables & Workstreams:** Group related threads into top-level **Projects** with an editable **Living Brief**, **Deliverables** and **Workstreams** (with 1-click **Mark Done** & **Reopen**, inline sanitized HTML/plain email previews, and attachment insights), **Stakeholders** (grounded strictly in observed email header participants), and **Memory & Rules**.
- **Discover from Mail & Inline Auto-Learn:** Bootstrap projects from recent threads (`30 / 60 / 90` days) or enable **Projects Auto-Learn** to classify incoming mail continuously using local single-GPU-safe scheduling.
- **Human-in-the-Loop Review Queue (`Needs Review`):** Every AI-suggested project, workstream, email link, brief/subtask update, stakeholder, and skill lands in **Needs Review** first. Approving, renaming, merging, or dismissing writes structured **Project Memory** (`project_memory_facts`) that directly improves future routing.
- **Project Skills (Inbound-Triggered Automation):** Define or approve AI-suggested event-driven skills for recurring project workflows (for example, drafting a logistics update to a vendor when a last-minute participant change email arrives, or triggering a channel alert). Every draft email or alert is staged for your review and executed safely via `OutboundService` (without overwriting existing reply drafts).
- **My Day Project Grouping:** Toggle **Flat** vs. **Group by Project** on `My Day` to collapse duplicate project/subtask tasks into unified cards before agenda caps and deduplicate Daily Plan briefings.
- **Project-Scoped AI Chat:** Launch `/chat?project=<id>` directly from any project to isolate RAG search, email/thread lookups, and review-gated skill/memory tools strictly to that project's context.

### Calm Personal Executive Assistant (`My Day` & `Inbox`)
- **My Day Workspace:** Split `Today's Agenda` + `Needs Reply` rail with pure-Rust RFC 5545 / RFC 6047 `.ics` calendar invite extraction, AI Daily Plan scheduling, Quick Add tasks, global `Ctrl+K` Command Bar, and Evening Telegram Wrap-Up.
- **Streamlined Inbox:** Single pill bar (`Priority · Unread · All · Sent · Drafts`), `Threaded`/`Flat` split-pane viewer with `j`/`k` shortcuts, auto-bundled `Marketing & Newsletters`, inline `+ Add to Agenda`, `⭐ VIP`, and `🔇 Mute Sender` controls.

### Multi-Connector Mail Sync & 1:1 Outlook Draft Parity
- **4 Native Connectors:** `IMAP/SMTP`, `Microsoft 365` (`ms_graph`, Device Code OAuth2), `Google / Gmail` (OAuth2), and `Corporate OWA (Browser)` (`owa_cdp` via Chrome/Edge WebSocket CDP for SSO/MFA environments).
- **Safe Outbound & Drafts:** Per-account `two_way_sync` toggle (default off), native reply threading & quoting, 1:1 Outlook hard line-break rendering with live **Outlook Preview**, optional **"Sent via Axiom"** footer, and durable `outbound_queue` Undo-Send.

### Multi-Provider AI, Split Embeddings & Single-GPU VRAM Scheduling
- **Flexible Providers:** Supports OpenAI-compatible APIs, Anthropic, Google Gemini, **LM Studio**, **Ollama**, and **Antigravity CLI (`agy`)** with live model and thinking-effort discovery.
- **Dedicated Embedding Provider Role:** Pair a cloud or `agy_cli` Chat/Vision provider with a local LM Studio / Ollama embedding provider simultaneously.
- **3-Lane AI Priority Queue:** Independent `Generation`, `OcrVision`, and `Embedding` lanes with configurable parallel concurrency (persisted across restarts), strict foreground-to-embedding phase draining, single-flight cold loads, and per-host model affinity to prevent single-GPU VRAM thrashing.

### 24-Tool Agentic RAG Chat, Forensics & Native Exports
- **24-Tool Streaming SSE Assistant:** User/account/project-scoped hybrid search (SQLite `FTS5` BM25 + embedded little-endian `f32` vectors with Reciprocal Rank Fusion), parallel XML tool execution with guaranteed final synthesis, citations, client-side `MermaidSvg` diagrams, and pure-Rust UTF-8 Turkish exports (`PDF`, `DOCX`, `XLSX`, `HTML`, `Markdown`, `CSV`, `JSON`).
- **Zero-Container CAS & OCR:** Local SHA-256 Content-Addressable Storage (`data/storage/`) with streaming ZIP downloads; pure-Rust PDF (`lopdf`, `pdf-extract`, `hayro`), image (`image`, `tiff`), Office (`.docx`, `.xlsx`, `.pptx`, legacy `.xls`/`.ppt`/`.msg` via `cfb`), `.eml`, ODF (`.odt`, `.ods`, `.odp`), `.rtf`, and bounded `.zip` extraction; portable `tesseract` + `.tessdata` OCR with lossless PDF page rotation and automatic Vision LLM fallback.
- **Notifications, Security & Multi-Origin Access:** Fail-closed Telegram bot + SSRF-guarded Discord/Slack/Webhook alerts, `HH:MM` Quiet Hours, SLA deadline reminders, `AES-256-GCM` credential encryption (`data/.master.key` or `ENCRYPTION_KEY`), `Argon2id` password hashing, `HS256` JWT + refresh rotation across `localhost`, LAN HTTP, and reverse-proxy/Cloudflare Tunnel HTTPS, and structured diff-aware audit logging.

---

## Architecture Overview

Axiom is organized as a 3-crate Cargo workspace:

- **`crates/axiom-shared`** — Pure-Rust, WASM-compatible DTOs (`#[serde(rename_all = "camelCase")]`), enums, domain models (including Projects, Workstreams, Memory Facts, Skills, and Proposals), outbound HTML/Markdown formatters, Antigravity CLI (`agy`) provider metadata, and Unicode-NFC Turkish diacritic-insensitive search folding (`fold_for_search`).
- **`crates/axiom-server`** — Single-binary **Axum 0.8** backend (`default-run = "axiom-server"`), embedding the compiled WASM UI (`crates/axiom-ui/dist/`) and localization packs (`langs/`) via `rust-embed`:
  - **Bundled SQLite** (`rusqlite` with `bundled` SQLite source): WAL mode, `foreign_keys = ON`, `synchronous = NORMAL`, `busy_timeout = 10s`, versioned migrations (`001`–`009`), FTS5 BM25 full-text search, and embedded `f32` vector BLOBs with RRF hybrid RAG.
  - **Core Services:** `ProjectService`, `ProjectBrainService`, `AiQueue`, `LocalModelAffinityCoordinator`, `PipelineService`, `OutboundService`, `ChatAgentService` (24 tools), `ExportService`, `SlaService`, `DigestService`, `NotificationService`, and `AuditService`.
  - **Scope Note:** Microsoft Teams integration is deferred (only polymorphic `source_type` / `channel_type` schema extensibility is reserved).
- **`crates/axiom-ui`** — **Leptos 0.8** CSR WebAssembly SPA compiled with `trunk`, featuring 5-item navigation (`My Day`, `Inbox`, `Projects`, `AI Assistant`, `Settings`), 5 themes (`Dark`, `Light`, `Solarized Light`, `Solarized Dark`, `Colorful`), `1,330` live hot-reloadable EN/TR localization keys (`langs/en.json`, `langs/tr.json`), client-side `MermaidSvg` rendering, AI Queue Inspector, and Attachment Forensics Modal.

An independent opaque-box E2E test suite lives in `e2e/` (separate `[workspace]`).

---

## Building from Source

### 1. Linux Build

Prerequisites:
- Rust toolchain (`rustup`, `cargo`, `rustc`)
- WebAssembly target and Trunk bundler:
  ```bash
  rustup target add wasm32-unknown-unknown
  cargo install trunk
  ```

Build the embedded Leptos WASM UI first, then the single `axiom-server` binary (non-Windows builds use `rustls` with `ring`):

```bash
cd crates/axiom-ui && trunk build --release && cd ../..
cargo build --release -p axiom-server
```

Output binary:
- `target/release/axiom-server`

---

### 2. Windows (`x86_64-pc-windows-msvc`) Single-Binary Build

Axiom is configured for standalone native Windows single-binary builds without OpenSSL, CMake, or NASM dependencies:

- `.cargo/config.toml` sets static CRT linking on MSVC:
  ```toml
  [target.x86_64-pc-windows-msvc]
  rustflags = ["-C", "target-feature=+crt-static"]
  ```
- `crates/axiom-server/Cargo.toml` splits TLS by target platform:
  - `cfg(not(windows))` uses `rustls` (`ring` backend).
  - `cfg(windows)` uses `native-tls` (Win32 SChannel) — zero OpenSSL or `aws-lc` build dependencies required.

Prerequisites on Windows:
- Visual Studio Build Tools (MSVC `x86_64-pc-windows-msvc` C++ build tools)
- Rust toolchain (`rustup target add wasm32-unknown-unknown`) + `cargo install trunk`

Build natively on Windows (PowerShell):

```powershell
cd crates\axiom-ui
trunk build --release
cd ..\..
cargo build --release --target x86_64-pc-windows-msvc -p axiom-server
```

Output binary:
- `target\x86_64-pc-windows-msvc\release\axiom-server.exe`

---

## Running & CLI Flags

`axiom-server` supports CLI flags with environment variable fallbacks:

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `--port <u16>` | `PORT` | `3000` | HTTP/WebSocket bind port (`0.0.0.0:<port>`) |
| `--data-dir <path>` | `DATA_DIR` | `data` | Persistent runtime data directory |
| `--langs-dir <path>` | `LANGS_DIR` | `langs` | External i18n pack override/extension directory |
| `--open` | — | `false` | Open `http://127.0.0.1:<port>` in default browser on startup |
| `--no-tray` | `AXIOM_NO_TRAY` | `false` | Disable the desktop system tray icon (headless / terminal-only mode) |
| `--reset-admin-password <pw>` | — | — | Reset password (`>= 8` chars) for all admin users in `DATA_DIR` and exit |

Relative `--data-dir` and `--langs-dir` paths resolve in order: CWD (if existing), `<exe_dir>/<dir>`, then workspace root `<dir>`.

### Desktop System Tray & Live Console

By default (unless `--no-tray` / `AXIOM_NO_TRAY=1` is set), `axiom-server` runs cleanly in your OS system tray with an online indicator badge and writes logs to `data/axiom.log`:

- **Windows (`axiom-server.exe`):** Launches silently into the notification area with zero terminal window flash. **Left-click** opens Axiom in your browser; **Right-click** provides **Open Axiom**, **Open / Hide Console** (toggles a live log console window with recent startup logs replayed), **About Axiom**, and **Exit Axiom** (clean WAL-checkpointing shutdown).
- **Linux (`axiom-server`):** Registers a pure-Rust D-Bus StatusNotifierItem tray icon (zero GTK dependencies; automatically falls back to headless mode if no tray host is present). **Left-click** opens Axiom; **Right-click** provides **Open Axiom**, **Open Console (Logs)** (tails `data/axiom.log` in a terminal or opens the web System Logs view), **About Axiom**, and **Exit Axiom**.

### Graceful Shutdown

Clean shutdown is triggered by **`SIGINT` (`Ctrl+C`)**, **`SIGTERM`** (Unix), or **`POST /api/system/shutdown`** (Admin only):
1. Terminates active AI queue tasks and cancels background supervisors (pipeline, outbound dispatcher, SLA checker, Telegram poller, digest scheduler).
2. Closes active OWA CDP browser sessions.
3. Drains in-flight HTTP connections (up to a `1.2s` drain guard).
4. Runs `PRAGMA wal_checkpoint(TRUNCATE);` on `sqlite.db` before exiting `0`.

---

## Portable Directory Layout (`data/`, `.tessdata/`, `langs/`)

To run Axiom as a portable installation, place `axiom-server` (or `axiom-server.exe`) alongside optional `data/` and `langs/` directories:

```text
<app_dir>/
├── axiom-server                        # (or axiom-server.exe on Windows)
├── data/                               # --data-dir / DATA_DIR
│   ├── sqlite.db                       # Embedded SQLite WAL DB (migrations 001–009, FTS5 + f32 vectors)
│   ├── .master.key                     # Auto-generated 32-byte AES-256-GCM key (0600 Unix; overridden by ENCRYPTION_KEY)
│   ├── storage/
│   │   └── {s1}/{s2}/{sha256}.{ext}    # SHA-256 Content-Addressable Storage blobs
│   ├── browser-profiles/
│   │   └── {account_id}/               # Per-account Edge/Chrome CDP profiles for owa_cdp
│   └── .tessdata/                      # Optional portable Tesseract language models
│       ├── eng.traineddata
│       ├── tur.traineddata
│       └── osd.traineddata
└── langs/                              # --langs-dir / LANGS_DIR (overrides/extends embedded en.json & tr.json)
    ├── en.json
    └── tr.json
```

### OCR & Vision LLM Fallback Discovery

- **Tesseract Binary**: Discovered from `TESSERACT_PATH` env var, `<data_dir>/bin/tesseract.exe` (Windows), standard system paths, or `PATH`.
- **Tessdata Models**: Discovered from `<data_dir>/.tessdata`, `TESSDATA_PREFIX` env var, `./data/.tessdata`, or system `tessdata` directories (`eng.traineddata` and `tur.traineddata` required; `osd.traineddata` optional for orientation detection).
- **Vision LLM Fallback**: If `tesseract`/`.tessdata` is unavailable or extracted text fails quality checks (`is_gibberish`), Axiom automatically routes non-blank page images to the user's configured Vision-capable LLM provider (`OcrVision` AI queue lane).

---

## Verification & Test Commands

Run workspace static analysis and unit/integration tests:

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Run the independent opaque-box E2E suite (requires release UI + server binary built first):

```bash
cargo test --manifest-path e2e/Cargo.toml --lib
AXIOM_BIN=./target/release/axiom-server cargo test --manifest-path e2e/Cargo.toml
```

---

## Contributing

Contributions are welcome under the Apache License 2.0. Please read [`CONTRIBUTING.md`](./CONTRIBUTING.md) before opening a pull request.

## License & Attribution

Copyright 2026 Yigit Erzin.

- **Open-Source License:** Axiom is licensed under the **Apache License, Version 2.0** — see [`LICENSE`](./LICENSE) for the full license text.
- **Attribution & Notices:** See [`NOTICE`](./NOTICE) for copyright and distribution attribution notices.
- **Third-Party Licenses:** See [`THIRD_PARTY_LICENSES.md`](./THIRD_PARTY_LICENSES.md) for third-party Rust crates (including unmodified `MPL-2.0` components under §3.3), embedded DejaVu Fonts ([`crates/axiom-server/assets/fonts/LICENSE.txt`](./crates/axiom-server/assets/fonts/LICENSE.txt)), bundled SQLite, and optional Tesseract `.tessdata` models.
- **Zero Personal or Institutional Data:** This open-source repository distributes strictly generic software source code, localization packs, and non-sensitive documentation. It contains **zero** real emails, attachments, institutional datasets, personal data, or private credentials.
