# Axiom — Pure-Rust Self-Contained Email Intelligence Platform

[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://www.apache.org/licenses/LICENSE-2.0)

Axiom is a 100% pure-Rust email intelligence platform built as a single self-contained executable with zero containers, zero external databases, and zero `aws-lc` dependencies.

## Architecture Overview

Axiom is organized as a 3-crate Cargo workspace:

- **`crates/axiom-shared`** — Pure-Rust, WASM-compatible DTOs (`#[serde(rename_all = "camelCase")]`), enums, domain models, Antigravity CLI (`agy`) provider metadata, and Unicode-NFC Turkish diacritic-insensitive search folding (`fold_for_search`).
- **`crates/axiom-server`** — Single-binary **Axum 0.8** backend (`default-run = "axiom-server"`), embedding the compiled WASM UI (`crates/axiom-ui/dist/`) and localization packs (`langs/`) via `rust-embed`:
  - **Bundled SQLite** (`rusqlite` with `bundled` SQLite source): WAL mode, `foreign_keys = ON`, `synchronous = NORMAL`, `busy_timeout = 10s`, versioned migrations (`001`–`006`), FTS5 BM25 full-text search, and embedded little-endian `f32` vector BLOBs with Reciprocal Rank Fusion (RRF) hybrid RAG.
  - **Security & Auth**: Zero-config `AES-256-GCM` credential encryption (`data/.master.key` or `ENCRYPTION_KEY`), `Argon2id` password hashing, multi-device `HS256` JWT + refresh token rotation, single-use stream tickets, HMAC-SHA256 signed media URLs, SSRF DNS/IP guards, and audit logging.
  - **Zero-Container CAS & OCR**: Local SHA-256 Content-Addressable Storage (`data/storage/`) with streaming ZIP downloads; pure-Rust PDF (`lopdf`, `pdf-extract`, `hayro`), image (`image`, `tiff`), Office (`.docx`, `.xlsx`, `.pptx`, legacy `.xls`/`.ppt`/`.msg` via `cfb`), `.eml`, ODF (`.odt`, `.ods`, `.odp`), `.rtf`, and bounded `.zip` extraction; portable `tesseract` + `.tessdata` OCR with lossless PDF page rotation and automatic Vision LLM fallback.
  - **Connectors, Pipeline & Outbound**: `imap_smtp`, `ms_graph` (Device Code OAuth2), `gmail` (OAuth2), and `owa_cdp` (Chrome/Edge WebSocket CDP), per-account `two_way_sync` toggle (default off), deterministic rules + CRM + LLM analysis + auto-drafting + SLA ingestion pipeline, `ammonia`-sanitized scriptless iframe HTML viewer with Smart Dark-Mode CSS and tracking-pixel blocking, and durable `outbound_queue` Undo-Send.
  - **Agentic Chat, Exports & Notifications**: 18-tool user/account-scoped agentic RAG chat over SSE + native WebSocket hub (`/api/ws`), pure-Rust UTF-8 Turkish PDF/DOCX/XLSX/HTML/Markdown/CSV/JSON exports, fail-closed Telegram bot + SSRF-guarded webhooks, Quiet Hours, SLA deadline reminders, and scheduled Daily/Weekly digests.
  - **Scope Note**: Microsoft Teams integration is deferred (only polymorphic `source_type` / `channel_type` schema extensibility is reserved).
- **`crates/axiom-ui`** — **Leptos 0.8** CSR WebAssembly SPA compiled with `trunk`, supporting 5 themes (`Dark`, `Light`, `Solarized Light`, `Solarized Dark`, `Colorful`), complete EN/TR localization (`langs/en.json`, `langs/tr.json`), client-side `MermaidSvg` rendering, split-pane Inbox (`Threaded`/`Flat`, `j`/`k` shortcuts), AI Queue Inspector, and Attachment Forensics Modal.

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
│   ├── sqlite.db                       # Embedded SQLite WAL DB (migrations 001–006, FTS5 + f32 vectors)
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
