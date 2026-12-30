## Axiom `v0.1.0-alpha-bugfix` — Stability, Performance & UI Hardening Release (`Apache-2.0`)

This bugfix release builds on **`v0.1.0-alpha`** with **44+ audit remediations** plus UI modal, iconless-button, and Drafts-aware reply fixes across **Windows (`x86_64`)** and **Linux (`x86_64`)**:

- **In-Place GitHub Auto-Updater & Release Asset Sync:** Non-blocking startup & manual **Check for Updates** + **Update & Restart** under **Settings → Maintenance** (with sidebar update badge), hybrid GitHub Releases + Git Tag commit tree `SHA256SUMS.txt` verification, ELF/PE magic-byte & HTTPS GitHub host enforcement, atomic binary swap + SQLite WAL checkpoint respawn with 100% `data/` preservation, and automated `.github/workflows/publish-release.yml` release-asset publishing on `v*` tag pushes.
- **Backup, Restore & Data Integrity:** Fixed `.ext` CAS attachment preservation during backup/restore (both `{sha256}.{ext}` and legacy extensionless blobs) and made startup pending restore idempotent with copy+fsync+atomic-rename and rollback on mid-swap failure.
- **Reliability, Sync & AI Pipeline:** Hardened end-to-end streaming cancellation, `agy_cli` (`agy.cmd`, `0700` temp dirs, Windows UNC paths, bounded stderr drain), OWA CDP login teardown & display preflight, unified clean shutdown with SQLite WAL checkpoint, `--host` & `--reset-admin-password-stdin` CLI flags, empty-window IMAP cursor seeding, fail-closed SMTP auth, Gmail/pipeline sync cursor holdback on ingest errors, Drafts-aware clean AI reply regeneration, non-superseded shared-attachment RAG scoping, and strict ProjectBrain routing validation.
- **Performance & Memory Bounds:** Added a persistent 16-connection SQLite pool + migration `011_user_cas_overlays`, SQL-pushed inbox filtering/sorting/pagination, chunked bulk email batching, two-phase zero-copy top-K RAG vector search, O(1) targeted AI queue promotion with bounded batch dispatch (preserving single-GPU VRAM phase draining), `spawn_blocking` + bounded OLE2 parsers, single-decode OCR with `LazyLock` regexes, and streaming attachment downloads with `ETag` / `304 Not Modified`.
- **UI Safety, Offline Polish & Accessibility:** Modal confirmation dialogs for destructive actions (Full Reset, single & bulk email delete), modal-based Edit flows across Projects/Actions/Chat, text-only action buttons, honest inbox & command palette error surfacing with Retry, dirty-draft protection & full `Send`/`Forward` autosave, single-flight `/auth/refresh`, event-driven WebSocket lifecycle, timezone-aware timestamps, WCAG AA contrast in Solarized Dark & Colorful themes, zero external Google Fonts CDN calls, `:focus-visible` outlines, and keyboard/ARIA semantics across rows, selects, login, and modals.

---

## Axiom `v0.1.0-alpha` — Open-Source Alpha Release (`Apache-2.0`)

**Axiom** (`v0.1.0-alpha`) is a self-contained, local-first, **100% pure-Rust** personal email intelligence, project memory, hybrid RAG, and document forensics platform (`Axum 0.8` + statically bundled `SQLite` + embedded `Leptos 0.8` WebAssembly SPA), packaged as a **single self-contained executable** for **Windows (`x86_64`)** and **Linux (`x86_64`)** with zero containers, Node.js, Python, Docker, or external DLL dependencies.

---

### Downloads (Compiled Binaries & Source Code)

| File | Platform | What to Download |
| :--- | :--- | :--- |
| **`axiom-v0.1.0-alpha-windows-x86_64.zip`** | **Windows 10 / 11 (`x86_64`)** | **Recommended Windows Bundle** — `axiom-server.exe` (`+crt-static`, native Win32 SChannel TLS), `start-axiom.bat`, `langs/` (`en`/`tr`), `data/.tessdata/` OCR models (`eng`, `tur`, `osd`), `LICENSE`, `NOTICE`, `THIRD_PARTY_LICENSES.md`, `DEJAVU-FONTS-LICENSE.txt`, and `README.md`. |
| **`axiom-v0.1.0-alpha-linux-x86_64.tar.gz`** | **Linux (`x86_64`, `glibc`)** | **Recommended Linux Bundle** — `axiom-server` (`rustls`), `start-axiom.sh`, `langs/` (`en`/`tr`), `data/.tessdata/` OCR models (`eng`, `tur`, `osd`), `LICENSE`, `NOTICE`, `THIRD_PARTY_LICENSES.md`, `DEJAVU-FONTS-LICENSE.txt`, and `README.md`. |
| `axiom-v0.1.0-alpha-windows-x86_64.exe` | Windows 10 / 11 (`x86_64`) | Standalone single-file Windows executable. |
| `axiom-v0.1.0-alpha-linux-x86_64` | Linux (`x86_64`, `glibc`) | Standalone single-file Linux executable. |
| `axiom-v0.1.0-alpha-source.zip` / `.tar.gz` | Source | Complete pure-Rust Cargo workspace source (`crates/axiom-shared`, `crates/axiom-server`, `crates/axiom-ui`). |
| `SHA256SUMS.txt` | All | SHA-256 checksums for all release binaries and bundles. |

---

### Quick Start

#### Windows (10 / 11)
1. Download and extract **`axiom-v0.1.0-alpha-windows-x86_64.zip`**.
2. Double-click **`start-axiom.bat`** (or **`axiom-server.exe`** directly) — Axiom starts quietly in your Windows system tray (no black-and-white terminal window) and opens `http://127.0.0.1:3300`.
3. **Left-click** the tray icon to open Axiom; **Right-click** for **Open Axiom**, **Open / Hide Console** (live log window), **About Axiom**, and **Exit Axiom** (clean SQLite WAL shutdown).

#### Linux (`x86_64`)
```bash
tar -xzf axiom-v0.1.0-alpha-linux-x86_64.tar.gz
cd axiom-v0.1.0-alpha-linux-x86_64
./start-axiom.sh
```
On desktop Linux (KDE, GNOME with AppIndicator, XFCE, Waybar, etc.), Axiom registers a pure-Rust D-Bus system tray icon (left-click to open Axiom; right-click for **Open Axiom**, **Open Console (Logs)**, **About Axiom**, and **Exit Axiom**). Pass `--no-tray` (or `AXIOM_NO_TRAY=1`) for terminal-only/headless servers.

On first launch, Axiom presents the **First-Run Administrator Setup** screen so you can create your local administrator account and walk through the interactive setup wizard.

---

### Highlights in `v0.1.0-alpha`

- **Single-Binary Pure-Rust Stack & System Tray:** `Axum 0.8` HTTP/WebSocket server + bundled `SQLite` (`WAL`, `FTS5` BM25 + embedded little-endian `f32` vector hybrid RRF search, migrations `001`–`010`) + `rust-embed` `Leptos 0.8` WebAssembly UI (`+crt-static` & Win32 SChannel on Windows; `rustls` on Linux), with a bronze paper-plane desktop system tray icon (silent Windows GUI startup + toggleable live console, pure-Rust D-Bus tray on Linux + `data/axiom.log`, `--no-tray` for headless servers).
- **Projects, Living Workstreams & Review-Gated Project Skills *(Opt-In)*:** Organize related email chains into top-level **Projects** with editable **Living Briefs**, **Deliverables** & **Workstreams** (with 1-click **Mark Done** & **Reopen**, inline sanitized HTML/plain previews, and attachment insights), header-verified **Stakeholders**, **Memory & Rules**, email-centric idempotent **Discover from Mail** (`30 / 60 / 90` days & **All mail**, live 100% email coverage preview, unlimited windowed batching, and opt-in re-check for skipped non-project mail) & inline Auto-Learn, human-in-the-loop **Needs Review** queue, inbound-triggered **Project Skills** (review-gated draft emails & channel alerts via `OutboundService`), and server-side **My Day `Group by Project`** deduplication.
- **Calm Personal Executive Assistant (`My Day`, `.ics` Agenda & `Ctrl+K`):** 5-item navigation (`My Day`, `Inbox`, `Projects`, `AI Assistant`, `Settings`), Split `Today's Agenda` + `Needs Reply` rail with pure-Rust RFC 5545 / RFC 6047 `.ics` calendar invite extraction, 1-click `ComposeDrawer` draft launch, global `Ctrl+K` Command Bar, and Evening Telegram Wrap-Up (`✅ Done` / `↪ Roll to Tomorrow`).
- **Streamlined Inbox & 1-Click Sender Policies:** Single pill bar (`Priority · Unread · All · Sent · Drafts`), persisted per-page size selector (`25 / 50 / 100 / 200` across Threaded & Flat views), auto-bundled `Marketing & Newsletters (N)` strip, row hover quick-actions, and inline `+ Add to Agenda`, `⭐ VIP`, and `🔇 Mute Sender` controls.
- **Multi-Connector Mail Sync, Guided AI Drafting & 1:1 Outlook Parity:** Native `IMAP/SMTP`, `Microsoft 365` (Device Code OAuth2), `Google / Gmail` (OAuth2), and `Corporate OWA (Browser)` via WebSocket CDP (interactive SSO/MFA sign-in with Microsoft Edge target/COOP recovery + REST/service.svc sync), open-first **Guided AI Draft & Refine** bar across Inbox and Compose (`Reply`, `Reply All`, `Forward`, and `New Compose` with Subject suggestion, surgical revision preserving manual edits, 1-click Undo & Regenerate, `Shorter / More formal / Friendlier / Translate EN ↔ TR` chips, attachment & linked Project context grounding, and debounced local auto-save), native reply threading & quoting, 1:1 Outlook hard line-break rendering with live **Outlook Preview** and optional **"Sent via Axiom"** footer, per-account two-way sync controls, and durable Undo-Send.
- **Attachment Forensics & Portable OCR:** Local SHA-256 Content-Addressable Storage (`data/storage/`), digital PDF (`lopdf`, `pdf-extract`, `hayro` page thumbnails, lossless page rotation), Office/ODF/EML/MSG/RTF/ZIP extraction, pre-bundled `eng+tur+osd` Tesseract OCR models, and Vision LLM fallback.
- **3-Lane AI Priority Queue, Dedicated Embedding Role & Single-GPU VRAM Affinity:** Independent Generation, Embedding, and OCR/Vision lanes with configurable parallel concurrency (persisted across restarts), dedicated **Embedding Provider** role (e.g. cloud or `agy_cli` Chat/Vision paired with local LM Studio / Ollama embeddings), strict foreground-to-embedding phase draining & per-host model affinity to prevent single-GPU VRAM thrashing, single-flight cold loads, live cancellation, and sandboxed `agy_cli` live model & thinking-effort discovery.
- **24-Tool Project-Scoped Agentic RAG Assistant & Native Deliverables:** User/account/project-scoped streaming SSE chat (`/chat?project=<id>`) with parallel XML tool execution, guaranteed final synthesis turn, citations, client-side `MermaidSvg` diagrams, and pure-Rust UTF-8 Turkish exports (`PDF`, `DOCX`, `XLSX`, `HTML`, `Markdown`, `CSV`, `JSON`).
- **Unified Design System, Branding, Audit Diffs & Multi-Origin Access:** Theme-aware Axiom (`No cloud. Just sky`) branding across sidebar, login, and About; `HH:MM` Quiet Hours dropdowns; structured `SETTINGS_UPDATED` audit diffs; per-request HTTPS cookie handling across `localhost`, LAN HTTP, and reverse-proxy/Cloudflare Tunnel HTTPS; `--reset-admin-password` CLI flag; 5 themes (`Dark`, `Light`, `Solarized Light`, `Solarized Dark`, `Colorful`); and **1,363** live hot-reloadable **English** / **Türkçe** (`langs/`) localization keys.
