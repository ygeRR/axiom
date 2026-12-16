# AXIOM — Master Product, Technical & Operational Reference

**Document Classification:** Single Source of Truth / Master Knowledge Base  
**Application:** Axiom (`v0.1.0-alpha`) — AI-Powered Personal Executive Assistant & Email Intelligence Platform  
**Architecture:** 100% Pure-Rust Single Binary (Axum Backend + Leptos WebAssembly SPA + Bundled SQLite WAL)  
**Maintainer:** Yigit Erzin ([yigiterzin.com](https://yigiterzin.com)) · **License:** Apache License 2.0 (`SPDX: Apache-2.0`) · **Repository:** [github.com/ygeRR/axiom](https://github.com/ygeRR/axiom)  
**Primary Use:** Authoritative engineering, operational, and product specification for developer onboarding, architecture reviews, and downstream executive synthesis by Gemini.

---

## 1. Executive Overview, Personal Assistant Vision & Value Proposition

### 1.1 What Is Axiom?

**Axiom** is a self-contained, sovereign, AI-powered **Personal Executive Assistant and Email Intelligence Platform** engineered in **100% pure Rust**. Instead of functioning as a passive mail client or brittle web wrapper, Axiom connects directly to a user's real mailboxes (**IMAP/SMTP**, **Microsoft Graph OAuth2**, **Google Gmail OAuth2**, and corporate **OWA via Chrome/Edge DevTools CDP**) and transforms every incoming email and attachment into live notifications, structured action items, deadline reminders, AI reply drafts, searchable hybrid RAG memory, and a prioritized daily schedule (**My Day**).

The entire platform—backend API server, cryptographic vault, email sync engine, OCR & Office/PDF parsers, agentic assistant, notification supervisors, embedded SQLite database, and interactive browser UI—ships inside **one standalone native executable** (`axiom-server` / `axiom-server.exe`) with zero Docker containers, zero Node.js/npm runtime dependencies, zero `aws-lc` native crypto dependencies, and zero OpenSSL DLL/SO runtime requirements.

### 1.2 The Operational Problems Axiom Solves

| Challenge in Daily Email & Personal Operations | How Axiom Solves It |
| :--- | :--- |
| **Fragmented Mailboxes Across Work & Personal Accounts** | Unified multi-connector engine supporting **IMAP/SMTP**, **Microsoft Graph** (Device Code OAuth2), **Gmail** (OAuth2 + History API), and corporate **OWA** (`owa_cdp`), with selectable folder sync and explicit per-account `two_way_sync` protection. |
| **High-Volume Inbox Fatigue & Missed Obligations** | Automated **PipelineService** analyzes inbound messages (priority, classification, sentiment, summary, action items, deadlines) and sent messages (personal commitments & expected follow-ups), routing them directly into **My Day**, **Actions**, and **SLA Reminders**. |
| **Signal Drowned Out by Spam & Marketing Alerts** | Non-spam **live desktop/WebSocket notifications** (`notification:email`) and instant **Telegram alerts** with `notified_at` backfill protection, `mute_marketing_notifications` (with VIP bypass), and local-timezone Quiet Hours (`disable_notification: true`). |
| **Lack of Daily Priority Structure** | **My Day** executive command center (`GET /api/my-day`, `POST /api/my-day/plan`, Telegram `/plan`) wakes expired snoozed tasks automatically and generates a cached, time-blocked AI Daily Executive Plan (`daily_plans`). |
| **Privacy & Confidentiality Risks of Cloud-Only AI Tools** | **100% Local-First Execution:** Encrypted SQLite vault (`AES-256-GCM` + `Argon2id`), local SHA-256 Content-Addressable Storage (`CAS`), and support for local **Ollama / LM Studio** as well as sandboxed **Antigravity CLI (`agy_cli`)** or OpenAI-compatible endpoints. |
| **Unreadable Attachments, Scanned Invoices & Tracking Pixels** | Zero-container pure-Rust parsers for PDF, Office (`.docx`/`.xlsx`/`.pptx`/OLE2 `.doc`/`.xls`/`.ppt`/`.msg`), ODF, RTF, EML, and bounded ZIPs, paired with Tesseract + Vision LLM OCR fallback and `ammonia` HTML email sanitization blocking remote tracking pixels & XSS. |
| **Concurrent AI Requests Crashing Local GPUs** | Built-in **3-Lane Priority AI Queue (`AiQueueService`)** governing `Generation`, `Embedding`, and `OcrVision` concurrency with interactive `High > Normal > Background` preemption, live WebSocket telemetry, and cooperative cancellation. |
| **Deployment Friction on Locked-Down Workstations** | Single compiled binary with static MSVC C Runtime (`+crt-static` on Windows) and embedded Leptos WebAssembly frontend (`rust-embed`)—launches directly from CLI or double-click with portable `data/` and `langs/` sibling discovery. |

### 1.3 Verified Platform & Codebase Telemetry Snapshot

| Metric Category | Verified Value | Implementation Details |
| :--- | :--- | :--- |
| **Pure-Rust Workspace Footprint** | **82,323 lines** | **91** `.rs` source files + **14** `.rs` integration test suites across `axiom-shared`, `axiom-server`, and `axiom-ui` (`0` JS/TS/npm production code) |
| **Independent E2E Test Suite** | **40,218 lines** | **23** `.rs` harness, mock server, and opaque-box test files across Tiers 1–5 (`300` E2E test functions) |
| **Embedded Database Schema** | **8 migrations** | **26 schema objects** (`25` relational tables + `rag_chunks_fts` FTS5 virtual table, including `calendar_events`) in SQLite WAL mode (`10s` busy timeout, `foreign_keys = ON`) |
| **HTTP & Realtime API Surface** | **23 route modules** | 22 nested REST routers + `mod.rs` core routes (`/health`, `/version`, `/system/shutdown`) + SSE streaming + `/api/ws` WebSocket hub |
| **AI Providers & Agent Tools** | **7 provider kinds · 18 tools** | `ollama`, `lmstudio`, `openai`, `groq`, `together`, `custom`, `agy_cli` (Antigravity CLI with live model & effort discovery) + 18 RAG/triage tools |
| **Exports & Mermaid Diagrams** | **7 formats** | Native pure-Rust `pdf`, `docx`, `xlsx`, `html`, `md`, `csv`, `json` exports + SVG/PDF Mermaid diagrams |
| **Frontend SPA & Styling** | **4-item calm nav · 5 themes** | Leptos `0.8.23` CSR WebAssembly SPA (`My Day`, `Inbox`, `AI Assistant`, `Settings` + global `Ctrl+K` Command Bar across `Dark`, `Light`, `Solarized Light`, `Solarized Dark`, `Colorful`) |
| **Localization (`i18n`) Coverage** | **1,065 verified keys** | Built-in `en.json` & `tr.json` with 100% key & `{placeholder}` parity + hot-reloadable `--langs-dir` JSON packs |
| **Workspace Verification Gate** | **114 / 114 passing** | `cargo clippy --workspace --all-targets -- -D warnings` (`0` warnings), `trunk build --release`, and `cargo test --workspace` |

---

## 2. System Architecture & Pure-Rust Technology Stack

### 2.1 End-to-End Architecture Diagram

```mermaid
flowchart TB
    Browser["User Browser / PWA (Leptos 0.8 WASM SPA)"]
    Telegram["Telegram Bot API (Long-Polling + Inline Keyboards)"]
    MailExt["External Mail Servers (IMAP/SMTP · MS Graph · Gmail · OWA CDP)"]
    AiExt["AI Backends (Ollama · LM Studio · OpenAI-Compat · Antigravity agy CLI)"]

    subgraph Binary["axiom-server Standalone Binary"]
        Router["Axum 0.8 Router (/api/* + SPA rust-embed + /api/ws + SSE)"]
        Security["Argon2id · HS256 JWT · AES-256-GCM Vault · SSRF DNS/IP Guard"]
        Sup["5 Async Supervisors (Sync · Outbound Undo-Send · SLA · Telegram · Digest)"]
        Queue["AiQueueService (3 Priority Lanes: Generation · Embedding · OcrVision)"]
        Ingest["Pipeline & Forensics (Parser · OCR · ammonia HTML · CAS · FTS5 + f32 Vector RAG)"]
        DB["Bundled SQLite 3 (WAL · migrations 001-007 · FTS5 · daily_plans)"]
    end

    Browser <-->|"HTTP JSON · SSE · WebSocket"| Router
    Router --> Security
    Security --> DB
    Router --> Sup
    Sup <--> MailExt
    Sup <--> Telegram
    Sup --> Queue
    Router --> Queue
    Queue <--> AiExt
    Sup --> Ingest
    Ingest --> DB
    Ingest -->|"SHA-256 CAS Blobs & .tessdata"| Disk["Portable data/ & langs/ Directory"]
```

### 2.2 Three-Crate Cargo Workspace Breakdown

The core workspace (`Cargo.toml`, Rust 2021 edition, workspace version `0.1.0-alpha`, `resolver = "2"`) cleanly separates shared contracts, backend services, and WebAssembly UI (`[profile.dev]` and `[profile.test]` set `debug = 0` to prevent multi-GB DWARF debug symbol bloat):

| Crate | Source Files | Test Files | Lines of Rust | Responsibility |
| :--- | :---: | :---: | :---: | :--- |
| **`crates/axiom-shared`** | 6 | inline (`13` tests) | **5,609** | Platform-agnostic DTOs (`dtos.rs`, `camelCase`), enums & defaults (`models.rs`, `UserSettingsDto`), 5 configurable system prompts & XML tool schemas (`prompts.rs`), Turkish NFC search folding & subject normalization (`text.rs`), pure-Rust Mermaid parser & layout/SVG engine (`mermaid.rs`), and branding/license constants (`lib.rs`). |
| **`crates/axiom-server`** | 58 | 14 suites (`95` tests) | **60,670** (`45,681` src + `14,989` tests) | Axum HTTP/WebSocket server, `rust-embed` UI/i18n asset serving, SQLite migrations (`001`–`007`) & `DbPool`, Argon2id/HS256/AES-256-GCM security, 23 route modules, 4 email connectors, ingestion pipeline, SSRF guard, Antigravity `agy` CLI & OpenAI/Ollama adapters, 3-lane GPU priority queue, SHA-256 CAS vault, pure-Rust parsers/OCR, hybrid FTS5+vector RAG, 18-tool agentic chat, 7 export formats, outbound Undo-Send queue, SLA supervisor, notifications, Telegram bot, and AI Daily Planner. |
| **`crates/axiom-ui`** | 27 | — | **16,044** (+ `2,786` CSS) | Pure-Rust Leptos `0.8.23` CSR WebAssembly SPA compiled via Trunk: 6 primary views, reusable modals/drawers (`EmailViewer`, `ComposeDrawer`, `CustomSelect`, `AiQueueModal`, `FloatingChatWidget`, `OnboardingWizard`, `FolderSelectorModal`, `UndoSendToast`, `MermaidSvg`), reactive `AuthContext`/`WsContext`/`AppPreferences`, `I18nContext` (`tr!` macro), and 5 themes. |
| **Core Workspace Total** | **91** | **14** (`108` tests) | **82,323** | **100% Pure Rust** — Zero JavaScript, Zero TypeScript, Zero Node.js, Zero npm. |
| **`e2e/` (Separate Workspace)** | 14 | 9 (`300` tests) | **40,218** | Independent opaque-box HTTP/WS/mock-server verification harness (`axiom-e2e`) covering Foundation, Mail Pipeline, Storage/RAG, Feature Matrices F01–F20, Multi-Component Combinations, Real-World Scenarios, and Adversarial Security/Failure Injection. |

### 2.3 Core Dependency Matrix (Verified `Cargo.toml` Versions)

| Layer | Crate & Version | Role & Engineering Rationale |
| :--- | :--- | :--- |
| **Async Web & Routing** | `axum 0.8.9` (`multipart`, `macros`, `ws`), `axum-extra 0.12.6`, `tokio 1.43`, `tokio-util 0.7`, `tower 0.5`, `tower-http 0.6` | High-concurrency async server, 50 MiB upload limit, `HttpOnly` auth/refresh cookies, cooperative `CancellationToken`, credentialed CORS mirroring. |
| **Single-Binary Embedding** | `rust-embed 8.14` | Embeds compiled `crates/axiom-ui/dist/` WASM assets directly into `axiom-server` for single-file portability. |
| **Embedded Database** | `rusqlite 0.43.0` (`bundled`, `serde_json`, `chrono`) | Compiles SQLite C source directly into the binary with FTS5 + WAL enabled—zero `libsqlite3.so` or `sqlite3.dll` dependencies. |
| **Auth & Cryptography** | `aes-gcm 0.10`, `argon2 0.5`, `jsonwebtoken 12.0` (`rust_crypto`), `hmac 0.12`, `sha2 0.10`, `subtle 2.6`, `zeroize 1.8`, `cookie 0.18` | 100% pure-Rust cryptography enabling reproducible Linux & Windows static builds without OpenSSL (`zeroize` scrubs key material from memory). |
| **Cross-Platform HTTP & TLS** | `reqwest 0.13.5` (`tokio-rustls 0.26` + `ring` on non-Windows; `native-tls` Win32 SChannel on Windows), `tokio-tungstenite 0.28` | Platform-native TLS without OpenSSL DLLs or `aws-lc`; supports system proxies, streaming SSE, and CDP WebSocket sessions. |
| **Email, MIME & HTML Safety** | `async-imap 0.10`, `lettre 0.11`, `mail-parser 1.0.4`, `ammonia 4`, `html2text 0.14`, `pulldown-cmark 0.12` | Pure-Rust IMAP/SMTP transport, resilient MIME/RFC 822 decoding (`full_encoding`), Markdown-to-HTML composition, and XSS/tracking-pixel stripping. |
| **Document, PDF & OCR Stack** | `lopdf 0.47.0`, `pdf-extract 0.12.1`, `hayro 0.9.0`, `ttf-parser 0.25`, `image 0.25.10`, `tiff 0.11.3`, `calamine 0.38.0`, `quick-xml 0.37`, `zip 2.2`, `cfb 0.16.0`, `encoding_rs 0.8` | Sub-second digital PDF extraction, pure-Rust PDF-to-raster page rendering (`hayro`), lossless PDF rotation (`lopdf`), Office/ODF/OLE2 `.msg`/`.doc`/`.ppt` + Turkish `WINDOWS_1254` parsing, and ZIP extraction. |
| **Document Exports** | `rust_xlsxwriter 0.104`, `lopdf 0.47.0`, `ttf-parser 0.25` | Pure-Rust generation of UTF-8 Turkish PDF reports, multi-sheet `.xlsx` workbooks, `.docx` OOXML archives, sanitized `.html`, `.md`, `.csv`, and `.json`. |
| **Frontend WASM Stack** | `leptos 0.8.23` (`csr`), `leptos_router 0.8.17`, `gloo-net 0.6`, `gloo-timers 0.3`, `wasm-bindgen 0.2`, `web-sys 0.3` | Reactive CSR WebAssembly SPA using native Web APIs (`WebSocket`, `EventSource`/`ReadableStream`, `Notification`, `localStorage`, `FormData`, `Blob`) with zero JS bundles. |
| **CLI, Time & Logging** | `clap 4.5`, `chrono 0.4`, `unicode-normalization 0.1`, `tracing 0.1`, `tracing-subscriber 0.3`, `open 5.3` | CLI/env config, local timezone calculations (`FixedOffset`), NFC Unicode normalization, structured logging, and auto-opening browser (`--open`). |
| **Windows Static CRT** | `.cargo/config.toml` (`+crt-static` on `x86_64-pc-windows-msvc`) | Standalone Windows `.exe` requiring zero Visual C++ Redistributable (`VCRUNTIME140.dll`), zero OpenSSL, and zero external DLLs. |

### 2.4 Server Runtime, Portable Path Resolution & Graceful Shutdown

- **Bind Address & Request Cap**: Listens on `0.0.0.0:<port>` (default `3000`) with `DefaultBodyLimit::max(50 * 1024 * 1024)` (50 MiB) and CORS configured via `AllowOrigin::mirror_request()` + `allow_credentials(true)` exposing `Content-Disposition`.
- **Portable Sibling Resolution (`resolve_portable_dir`)**: Relative `--data-dir` (default `data`) and `--langs-dir` (default `langs`) paths resolve automatically in order: (1) current working directory if existing, (2) binary parent directory (`<exe_dir>/<dir>`), (3) workspace root fallback, or default relative target—letting users double-click the binary from anywhere.
- **5 Background Supervisors**: On startup, `axiom-server` launches cooperative tasks governed by `AppState::shutdown_token`:
  1. `PipelineService::spawn_sync_supervisor` (mailbox polling & interrupted analysis recovery)
  2. `OutboundService::spawn_dispatcher` (durable Undo-Send dispatch loop)
  3. `SlaService::spawn_supervisor` (event-woken SLA reminder evaluator)
  4. `TelegramService::spawn_polling_loop` (long-polling bot command/callback listener)
  5. `DigestService::spawn_scheduler` (scheduled Daily Plan / Weekly Digest cron loop)
- **Clean Shutdown Sequence**: Triggered via `SIGINT` (`Ctrl+C`), `SIGTERM` (Unix), or Admin `POST /api/system/shutdown`: cancels `shutdown_token`, drains/cancels active `AiQueueService` tasks, shuts down active OWA CDP browser sessions (`OwaSessionRegistry::shutdown_all`), allows up to `1200ms` HTTP connection drain, and runs `PRAGMA wal_checkpoint(TRUNCATE);` before exiting `0`.

---

## 3. Email Connectors, Ingestion Pipeline & Outbound Architecture

### 3.1 Multi-Protocol Connector Suite (`4` Live Backends)

Axiom connects directly to user mailboxes via four modular implementations under `crates/axiom-server/src/services/email/`:

| Provider Type (`AccountType`) | Transport & Auth Protocol | Sync & Capabilities | Safety & Recovery |
| :--- | :--- | :--- | :--- |
| **`imap`** (`imap_smtp.rs`) | `async-imap 0.10` + TLS (`rustls` / `SChannel`) + `lettre 0.11` SMTP | Folder discovery, selectable folder sync, UID cursor tracking, HTML/plain/inline-CID MIME parsing via `mail-parser`, SMTP send + IMAP Draft upload. | Handles `UIDVALIDITY` rotation safely; enforces strict CRLF header injection defense (`ensure_no_crlf`). |
| **`microsoft`** (`ms_graph.rs`) | Microsoft Graph REST API + **OAuth2 Device Code Flow** | Seamless corporate/personal Microsoft 365 login without local callback servers, automatic OAuth2 refresh token renewal on `401`, delta sync, draft & send support. | Encrypts OAuth tokens via `CryptoService`; honors `is_trashed` tombstones to prevent deleted mail re-ingestion. |
| **`google`** (`gmail.rs`) | Google Gmail REST API + **OAuth2 Authorization Code Flow** | Consent URL + code exchange (`/api/accounts/auth/gmail-*`), Gmail History API incremental sync with `404` full-resync fallback & paginated fetch, base64url MIME draft push & send. | Stores encrypted refresh/access credentials; configurable `GMAIL_REDIRECT_URI`. |
| **`owa_cdp`** (`owa_cdp.rs`) | Local **Chromium / Chrome / Edge DevTools Protocol (`WebSocket`)** | Zero-dependency corporate OWA automation for environments where IMAP/Graph are blocked; manages persistent per-account profiles (`data/browser-profiles/{account_id}/`), interactive login launch (`POST /api/accounts/{id}/owa-login`), DOM/API mailbox scraping, draft & reply actions. | Enforces SSRF validation on OWA URLs; restricts interactive browser session launch away from read-only `Viewer` roles; cleans up spawned browsers on shutdown. |

**Per-Account Controls (`email_accounts`)**: `selected_folders_json`, `initial_sync_days` (default `30`), `poll_interval_secs` (default `60`), `two_way_sync` (default `false` so read/archive/delete actions never mutate remote mailboxes unexpectedly unless opted in), `auto_draft_replies`, `custom_prompt`, `llm_provider_id` (override default AI provider per mailbox), and `is_enabled`.

### 3.2 Multi-Stage Email Ingestion, Pre-Filter Rules & AI Pipeline (`pipeline.rs`)

Every newly synced message flows through a deterministic-first, AI-enriched pipeline:

1. **Deduplication & Date Repair**: Matches `(account_id, provider_message_id)` or `internet_message_id`. If an authoritative header date (`has_authoritative_date`) or missing `internet_message_id` arrives during re-sync, repairs `emails.received_at`, updates `rag_chunks.received_at`, recomputes thread stats (`recompute_thread_stats`), and returns `IngestOutcome::Updated` without duplicating notifications or records.
2. **Thread Aggregation**: Groups messages into `email_threads` using `provider_thread_id` / `in_reply_to` / `references` / `normalize_subject_for_thread` (stripping multilingual prefixes such as `Re:`, `Fwd:`, `Ynt:`, `İlt:`).
3. **Contact CRM Upsert & Policy Resolution**: Upserts sender in `contacts` and resolves `ContactPolicy` (`vip`, `normal`, `summary_only`, `ignored`).
4. **Deterministic Pre-Filter Engine (`filter_rules`)**: Evaluates user/account `filter_rules` in ascending `priority_order` (`sender`, `domain`, `subject`, `header`, `body` -> actions to `skip`, set priority/classification, or attach labels) alongside built-in bulk/marketing heuristics (`List-Unsubscribe`, noreply headers, bulk footers). `ignored` contacts or skipped rules short-circuit AI cost (`analysis_status = 'skipped'`).
5. **Inbound vs. Sent AI Analysis (`AiQueueService` `Background`/`Normal` Lane)**:
   - Inbound emails use `DEFAULT_PROMPT_ANALYSIS` (plus optional `account.custom_prompt` override) to produce structured JSON: `classification` (`actionable`, `informational`, `spam`, `marketing`, `newsletter`), `priority` (`high`, `medium`, `low`), `sentiment` (`positive`, `neutral`, `negative`, `urgent`), concise 1–2 sentence `summary`, `actionItems` (`task`, `deadline`, `assignee`, `priority`), `topics`, and `requiresReply`.
   - Sent emails (`is_sent_by_me = 1`) use `DEFAULT_PROMPT_SENT_ANALYSIS` to extract **personal commitments** (`kind = 'outbound_commitment'`) and **waiting-on follow-ups** (`kind = 'waiting_followup'`).
   - Preserves completed (`done`) or `snoozed` tasks across re-analysis runs instead of overwriting user progress, and persists `ai_analysis_json` even when re-analyzing updated messages.
6. **Attachment Extraction & Hybrid RAG Indexing**: Stores binaries in SHA-256 CAS (`cas_blobs`), links `cid:` inline images, runs document/OCR text extraction, and stores NFC-normalized email + attachment vector chunks into `rag_chunks` + `rag_chunks_fts`.
7. **Auto-Draft & Live Notification Dispatch**: Optionally generates a tone-matched draft (`auto_draft_replies`) and triggers `NotificationDispatcher::notify_new_email`.
8. **Startup Recovery**: On server boot, `spawn_sync_supervisor` recovers any emails left interrupted in `'processing'` or `'pending'` state so crashes/restarts never strand un-analyzed mail.
9. **Safe Soft-Delete Tombstones**: Deleting an email sets `is_trashed = 1` (retaining `(account_id, provider_message_id)` tombstone so polling never re-imports deleted emails), removes non-`done` extracted `action_items`, cleans up/relinks RAG chunks, and recomputes thread statistics.

### 3.3 Security-First HTML Rendering & Sanitization (`html_email.rs`)

- **Ammonia Sanitization**: Strips `<script>`, `<iframe>`, `<form>`, event attributes (`onload`, `onclick`), `javascript:` URIs, and obfuscated CSS `url()` payloads (hex escapes `u\72l(...)`, comments `u/*x*/rl(...)`, `image-set()`, `-webkit-image-set()`).
- **Inline CID Rewriting**: Rewrites `cid:<content_id>` references (safely escaping regex metacharacters) into HMAC-SHA256 expiring signed inline URLs (`/api/attachments/download?sha256=...&exp=...&sig=...&inline=1`).
- **Remote & Protocol-Relative Pixel Blocking**: Rewrites external `http(s)://` and `//` image sources to `data-blocked-src="..."` on ingestion; unblocked dynamically at render time only when the user clicks *Load Images* or enables `allow_remote_images` for that contact.
- **Smart Dark-Mode CSS Adaptation**: Transforms harsh `#ffffff` light-on-dark surfaces for dark-mode viewing (`#16162a`) while preserving intentional explicit dark containers (`background-color: #000000`) and keeping light-colored foreground legible.

### 3.4 Durable Outbound Queue, Undo-Send & Provider Draft Sync (`outbound.rs`)

- **Compose Modes**: Supports fresh emails (`Send`), `Reply`, `ReplyAll`, and `Forward` with Markdown body (`pulldown-cmark` -> HTML) and Base64 attachments (5 MiB body limit, 25 MiB total attachment cap).
- **Configurable Undo-Send Window**: Inserts into `outbound_queue` with `status = 'queued'` and `send_after_at = now + undo_send_seconds` (configurable `0..60s`, default `5s`). Emits `"compose:queued"` over WebSocket to drive the frontend `UndoSendToast` countdown.
- **Atomic Cancellation**: `POST /api/compose/cancel/{pendingId}` atomically cancels queued messages before dispatch starts; returns **`409 Conflict`** if the dispatcher already transitioned the row to `'sending'` or `'sent'`.
- **Two-Way Provider Drafts**: `POST /api/compose/save-provider-draft/{emailId}` and `POST /api/compose/save-new-draft` push drafts directly to the user's external mailbox (`Drafts` folder via IMAP, MS Graph, Gmail, or OWA CDP) while persisting `emails.draft_reply` locally.

---

## 4. Personal Executive Assistant: My Day, Notifications, Actions, SLA & Telegram Bot

### 4.1 My Day Executive Command Center & AI Daily Planner (`/dashboard`, `routes/my_day.rs`, `daily_plans`)

Designed around the core purpose of Axiom as an everyday executive cockpit (`GET /api/my-day`, `POST /api/my-day/plan`):

- **Automatic Snooze Wakeup**: Every load of `/api/my-day` automatically wakes any `'snoozed'` action item whose `snooze_until <= now` back to `'todo'`, ensuring deferred obligations reappear right on schedule.
- **Unified Daily Triage Feed**:
  - **KPI & Queue Awareness**: Local calendar date (`timezoneOffsetMinutes`, default `180` = `UTC+03:00` TRT), unread count, emails received today, pending/failed AI job recovery button, and enabled mailbox sync controls (`Sync Mail`).
  - **Overdue & Today's Focus (`overdueActions`, `focusTodayActions`)**: Combines AI-extracted inbound deadlines with manually created personal tasks (`+ Add Task`), supporting 1-click **Done**, **Snooze** (`+4h` / tomorrow), and **View Source Email** (`EmailViewer` modal -> **Generate AI Draft** -> **Open in Reply**).
  - **Waiting-On Follow-Ups (`waitingFollowUps`)**: Tracks commitments made by the user and replies/deliverables awaited from others (`outbound_commitment` / `waiting_followup`).
  - **Quick-Reply Triage (`quickReplyEmails`)**: High-signal actionable unread/recent messages surfaced for rapid draft & reply without diving through raw folder trees.
  - **Account Health Strip**: Live sync timestamps, enabled/disabled badges, and connector error surface per account.
- **AI Daily Executive Plan (`DigestService::generate_daily_plan`)**: Synthesizes open `todo` actions + recent unread non-spam emails into an `executiveSummary` and time-blocked `topFocus` schedule (`timeLabel`, `title`, `rationale`, `priority`, `actionId`, `emailId`), cached per `(user_id, local_plan_date)` in SQLite `daily_plans` and pushable on demand to Telegram (**Send to Telegram** button or `/plan`).

### 4.2 Live Notification Pipeline & Anti-Noise Guardrails (`notifications.rs`)

- **All Non-Spam New Emails**: Replaced legacy `<4h`/high-only drops—every newly analyzed non-spam inbound email triggers a structured summary notification unless suppressed by user preferences.
- **Backfill Flood Prevention (`notified_at`)**: Migration `007_personal_assistant.sql` stamps historical emails as `'migrated'`, and `notify_new_email` records ISO timestamps (or `'skipped_spam'` / `'muted_marketing'`) atomically so re-syncing or server restarts never replay duplicate notifications.
- **Anti-Noise Filters**: Always suppresses `'spam'` classification and contacts marked `policy = 'ignored'`. When `mute_marketing_notifications = true` (default), mutes `'marketing'` and `'newsletter'` emails *except* from contacts marked **`vip`**.
- **Dual-Channel Delivery (Desktop + Telegram/Webhooks)**:
  - **Live Browser & Desktop Alerts**: When `enable_desktop_notifications = true` and outside local Quiet Hours, pushes WebSocket `"notification:email"` events rendered both as an elevated foreground toast (`z-index: 10030`) and native Browser `Notification` OS popups.
  - **Telegram Silent Quiet Hours**: Evaluates `quietHoursStart`..`quietHoursEnd` (supporting midnight wrap-around, e.g., `23..7`, using `timezoneOffsetMinutes`). During active Quiet Hours, desktop popups pause while Telegram alerts deliver with **`disable_notification: true`** so no overnight email is lost while sleep remains undisturbed.
  - **Inline Triage Buttons**: Every Telegram email alert attaches 4 interactive inline buttons: `✅ Mark Read`, `📥 Archive`, `✍️ AI Draft Reply`, and `🗑 Trash`.

### 4.3 Bidirectional Telegram Bot Assistant (`telegram.rs`)

- **Fail-Closed Authorization**: Outbound messages and inbound updates/callbacks strictly enforce non-empty numeric `authorizedChatIds`. Unauthorized chat IDs receive an explicit notice showing their chat ID and are rejected with zero data leakage.
- **Persistent Polling Offset**: Stores `lastUpdateId` in `user_settings` so restarting the server never drops or replays old Telegram commands.
- **Complete Command Suite (12 Commands + Plain-Text Q&A)**:
  - `/start`, `/help` — Interactive personal assistant overview & command guide
  - `/plan` — Generates or refreshes today's AI Daily Executive Plan immediately (unlocked anytime)
  - `/digest` — Triggers the official daily digest + PDF (`sendDocument`) respecting Quiet Hours & same-day deduplication
  - `/actions` — Lists top 10 pending `todo` actions with per-item `✅ Done` and `💤 Snooze` inline buttons
  - `/status` — Live summary of connected accounts, total/unread emails, pending actions, RAG chunks, and AI providers
  - `/ask <question>` *(or plain text without `/`)* — Runs full agentic RAG chat (18 tools + citations) scoped to isolated per-chat sessions (`[Telegram] #<chat_id>`)
  - `/search <query>` — Hybrid semantic + FTS5 email & attachment search
  - `/pinned` — Displays pinned assistant/user notes scoped strictly to that Telegram chat ID
  - `/export <format>` — Exports active Telegram chat session as `md`, `pdf`, `docx`, `json`, or `html` document
  - `/generate "<title>" <format>` — Prompts the AI writer and returns a formatted downloadable document (`sendDocument`)
  - `/newchat` — Starts a fresh isolated Telegram conversation session
- **Interactive Callback Actions (`handle_callback`)**: Handles `sys_stats`, `read:<id>`, `archive:<id>`, `delete:<id>` (tombstone soft-trash + open action cleanup + two-way sync), `draft:<id>` / `reply:<id>` (generates AI reply + attaches `💾 Save to Mail Drafts` button), `savedraft:<id>`, `done:<id>`, `snooze:<id>` (`+4 hours`), and `ask:<id>` — all enforcing `is_trashed = 0` checks.

### 4.4 Action Items Hub & Sub-Second SLA Supervisor (`routes/actions.rs`, `sla.rs`)

- **Actions Management**: Filterable by `inbound` vs. `outbound`, status (`todo`, `done`, `snoozed`), priority, date groups (`Today`, `Yesterday`, ISO dates), and Turkish-folded search; bulk `done` / `snooze` / `delete`; manual task creation (`POST /api/actions`, `source_type = 'manual'`).
- **Event-Driven SLA Supervisor (`SlaService`)**: Uses `tokio::sync::Notify` (`notify_wake()`) triggered whenever reminders are created or Quiet Hours settings change, evaluating due reminders within sub-second latency while respecting local-timezone Quiet Hours (`timezoneOffsetMinutes`) and emitting `sla:reminder` WebSocket + Telegram alerts.

### 4.5 Scheduled Daily & Weekly Digests (`digest.rs`)

- **Cron Scheduler with Midnight-Wrap Catch-Up**: Parses 5-field cron expressions (`digest_schedule`, default `"0 8 * * *"`) in the user's configured local clock (`user_local_clock`), including catch-up detection (`cron_due_after_quiet_hours`) when an evening schedule falls inside midnight-wrapping Quiet Hours.
- **Atomic Deduplication & Recovery**: Claims period execution via `background_jobs` (`digest:{user}:{daily|weekly}:{periodKey}`); failed deliveries mark `status = 'failed'` and clean up on retry rather than stranding `running` jobs, attaching clean PDF briefings (`axiom-daily-digest-*.pdf`).

---

## 5. AI Providers (including Antigravity CLI), 3-Lane Queue, CAS Storage, OCR & Hybrid RAG

### 5.1 Multi-Provider Abstraction & Antigravity CLI (`agy`) Integration (`ai.rs`, `agy_cli.rs`, `routes/providers.rs`)

Axiom supports **7 `ProviderKind` backends** (`ollama`, `lmstudio`, `openai`, `groq`, `together`, `custom`, and **`agy_cli`**) with per-user encrypted API keys, per-account provider routing, custom base URLs (SSRF-guarded on HTTP endpoints), model discovery, thinking/effort control, and live Ollama model pulls (`POST /api/providers/pull-model`):

- **Antigravity CLI (`ProviderKind::AgyCli`) Engine (`agy_cli.rs`)**:
  - **Executable Discovery & Validation**: Accepts bare `"agy"` (discovering `$PATH` and standard user locations such as `~/.local/bin`) or an explicit path verified to point to an executable named `agy` / `agy.exe`.
  - **Zero Mock Data — Live Introspection**:
    - `POST /api/providers/discover-models` invokes `agy models` directly to list live available models.
    - `POST /api/providers/model-effort` runs `agy -p "/effort" --model <id> --output-format json` in a sandboxed temp workspace, parsing real supported thinking/effort levels (`low`, `medium`, `high`, `xhigh`, `max`) and default effort for each model (cached 10 minutes via `EFFORT_CACHE_TTL`).
  - **Locked-Down Ephemeral Execution Sandbox**: Every `agy` invocation creates an isolated temporary directory (`TempDirGuard` cleaned up on drop) writing strict settings (`{"historySize":0,"permissions":{"deny":["read_file(*)","write_file(*)","command(*)","read_url(*)","execute_url(*)","download_url(*)","mcp(*)"]}}`) so the CLI cannot touch local filesystem tools, execute shell commands, or retain conversation logs outside Axiom.
  - **Streaming & Multimodal Vision Support**: Parses NDJSON streams via `--output-format stream-json`, cancels underlying child processes cleanly via `CancellationToken`, and automatically stages temporary PNG/image files when Vision prompts target an `agy_cli` provider.

### 5.2 Three-Lane Priority GPU Concurrency Governor (`ai_queue.rs`)

All AI inference across chat, analysis, drafting, embeddings, and vision OCR routes through `AiQueueService`:

| Queue Lane (`QueueLane`) | Default Concurrency | Runtime Range | Typical Workloads |
| :--- | :---: | :---: | :--- |
| **`Generation`** | **1** | `1..=16` | Interactive Agentic RAG Chat (`High`), AI Daily Plan, single draft/analysis (`Normal`), batch email analysis (`Background`) |
| **`Embedding`** | **2** | `1..=16` | Hybrid search query vectors (`High`) and batch email/attachment chunk vectorization (`Background`) |
| **`OcrVision`** | **1** | `1..=16` | Vision LLM OCR fallback on non-blank scanned images / unextractable PDFs |

- **Priority Preemption**: Tasks within each lane strictly dequeue in `TaskPriority::High > Normal > Background` order, breaking ties via monotonic FIFO sequence (`seq`).
- **Observability & Control**: Broadcasts live `ai:queue` state snapshots to WebSocket clients (`shell.rs` + `AiQueueModal`). Non-admins can cancel their own tasks; Admins inspect global queues, tune concurrency live (`POST /api/ai/queue/concurrency`), cancel any task (`POST /api/ai/queue/{taskId}/cancel`), or halt all queued/active jobs (`POST /api/ai/queue/terminate-all`).

### 5.3 Pure-Rust Content-Addressable Storage, Multi-Format Parsers & OCR (`storage.rs`, `parser.rs`, `ocr.rs`)

- **SHA-256 CAS Vault (`data/storage/`)**: Binary attachments are hashed (`SHA-256`) and stored at `data/storage/{sha256[0..2]}/{sha256[2..4]}/{sha256}.{ext}`. Traversal guards reject invalid hashes or zip-slip filenames, while `download-all` streams bounded ZIP archives (`sanitize_zip_entry_name`, case-insensitive duplicate filename disambiguation).
- **Per-User Overlays (`user_cas_overlays`)**: Shared immutable CAS blobs never leak edits between users—manual OCR text corrections (`PUT /api/attachments/{sha256}/text`), PDF orientation repairs (`POST /api/attachments/{sha256}/rotate` via `lopdf`), and anomaly dismissals are layered per `user_id`.
- **Zero-Container Multi-Format Extraction (`parser.rs`)**:
  - **PDF**: Pure-Rust `pdf-extract` / `lopdf` digital text extraction; lossless `/Rotate` manipulation; pure-Rust raster page previews (`hayro`) via `GET /api/attachments/{sha256}/pages`.
  - **Office & OpenDocument**: `.docx`, `.xlsx`, `.pptx`, `.odt`, `.ods`, `.odp` via `calamine`, `quick-xml`, and `zip` (with zip-entry count & decompression-ratio bomb protection).
  - **Legacy Binary OLE2**: `.doc`, `.xls`, `.ppt`, `.msg` via `cfb` supporting UTF-16LE and Turkish `WINDOWS_1254` codepage decoding.
  - **Mail, Text & Archives**: `.eml` (`mail-parser`), `.rtf`, plain text, and bounded `.zip` inspection.
- **Portable Tesseract + Vision LLM OCR (`ocr.rs`)**: Discovers `tesseract` (`TESSERACT_PATH`, `<data_dir>/bin/`, system `PATH`) and `eng`/`tur`/`osd` traineddata (`<data_dir>/.tessdata`, `TESSDATA_PREFIX`), decodes multi-frame TIFF/PNG/JPEG/BMP/WEBP images safely (overflow-checked dimensions), trims dark scan borders safely, and escalates low-quality or garbled scans (`is_gibberish`) to Vision LLMs on the `OcrVision` lane.

### 5.4 Local Hybrid RAG Engine (SQLite FTS5 + `f32` Vectors + RRF `K=60`) (`embeddings.rs`)

- **Turkish NFC Chunking**: Normalizes text to Unicode NFC (`DEFAULT_MAX_CHUNK_CHARS = 2000`, `DEFAULT_OVERLAP_CHARS = 200`), preserving Turkish diacritics (`ğ`, `ü`, `ş`, `ı`, `İ`, `ö`, `ç`) without corrupting sentence overlaps.
- **Model-Scoped Vector Storage**: Stores validated little-endian `f32` vector BLOBs (`vector_f32_le`, rejecting `NaN`, `Inf`, and zero-norm vectors) alongside precomputed L2 `norm`, `embedding_model`, and `vector_dim`. Transitioning embedding models preserves historical vectors so mixed-model corpora remain searchable until reindexed.
- **Reciprocal Rank Fusion (`RRF_K = 60.0`)**: Combines sanitized SQLite FTS5 BM25 keyword matches (`rag_chunks_fts` maintained automatically via SQLite `INSERT`/`UPDATE`/`DELETE` triggers) with exact cosine similarity over vector embeddings, scoped strictly by `user_id` and optional `account_id` / `email_id`.
- **Safe Attachment Relinking & Cleanup**: When emails are soft-trashed or purged, `relink_or_cleanup_attachment_rag_on_removal` removes orphaned chunks or relinks surviving sibling emails referencing the same SHA-256 attachment without leaving stale vectors.

---

## 6. Agentic AI Assistant (18 Tools), Mermaid Engine & Multi-Format Document Exports

### 6.1 Agentic Chat Architecture (`routes/chat.rs`, `services/chat_agent.rs`)

- **UI Access**: Available both as a full-screen workbench (`/chat`) and as a toggleable global `FloatingChatWidget` (controlled by Settings -> Appearance `enable_chat_bubble`, hidden by default for a clutter-free executive interface).
- **Session Lifecycle**: Per-user persistent sessions (`chat_sessions`, optional `account_scope_id` filter), AI auto-titling (`AUTO_TITLE_PROMPT`), full-text chat search (`GET /api/chat/search`), pinned messages, edit & truncate/branch, regenerate, and chat export (`GET /api/chat/{id}/export/{format}`).
- **Streaming & Cancellation**: Supports single-use stream tickets (`POST /api/auth/stream-ticket`), SSE incremental token/thinking/tool-step delivery (`GET /api/chat/stream/{messageId}`) with catch-up replay for late subscribers, WebSocket synchronization, and mid-stream cancellation (`POST /api/chat/{id}/message/{messageId}/stop`) that persists partial generated output cleanly.
- **Dual Tool-Calling Strategy (Native + XML 5-Turn Fallback)**: Sends OpenAI JSON tool definitions natively when supported; automatically activates `XML_TOOLS_INSTRUCTIONS` (`<tool_name>{...}</tool_name>`) for `agy_cli` or local models lacking function-calling schemas, executing up to a 5-turn agent loop (`merge_citations` preserves both email and attachment references).
- **Tombstone & RBAC Enforcement**: Read-only `Viewer` accounts are denied mutating chat tools, and all tools exclude or reject soft-trashed (`is_trashed = 1`) emails.

### 6.2 Complete 18-Tool Agent Inventory (`chat_agent.rs`)

| # | Tool Name | Access | Functional Capability |
| :---: | :--- | :---: | :--- |
| 1 | `fetch_email` | Read | Retrieve full email headers, body, AI summary, and attachment metadata by `email_id`. |
| 2 | `get_thread` | Read | Load chronological thread history by `email_id` or `thread_id`. |
| 3 | `get_attachment_text` | Read | Inspect extracted/OCR/user-edited attachment text by SHA-256 hash. |
| 4 | `search_emails` | Read | Execute hybrid FTS5 + cosine vector search across emails and attachments. |
| 5 | `summarize_unread` | Read | Fetch and summarize recent unread non-spam emails. |
| 6 | `get_dashboard_stats` | Read | Query live user email counts (total/unread/spam) and pending/overdue actions. |
| 7 | `generate_report` | Read | Aggregate email and action productivity metrics across the last `N` days. |
| 8 | `get_contact_info` | Read | Retrieve CRM profile, contact policy (`vip`, etc.), topics, and notes by email. |
| 9 | `archive_email` | Write | Archive an email locally (and remotely if `two_way_sync` enabled). |
| 10 | `change_priority` | Write | Update an email's priority (`high`, `medium`, `low`). |
| 11 | `flag_spam` | Write | Mark an email as `spam` and archive it out of the main triage stream. |
| 12 | `draft_reply` | Write | Generate an AI reply draft and optionally save directly to the provider's Drafts folder. |
| 13 | `create_action` | Write | Create a new user action item with optional deadline and source email link. |
| 14 | `complete_action` | Write | Mark an action item as `done` (`completed_at`). |
| 15 | `reschedule_action` | Write | Update an action item's `deadline_at` (`YYYY-MM-DD`). |
| 16 | `create_contact_note` | Write | Append persistent notes to a CRM contact record. |
| 17 | `set_reminder` | Write | Schedule a deadline SLA reminder on an email or action item (wakes SLA supervisor). |
| 18 | `generate_document` | Write/Export | Render formatted AI output into a downloadable `.pdf`, `.docx`, `.xlsx`, `.html`, `.md`, `.csv`, or `.json` artifact (`/api/chat/document/{docId}`). |

### 6.3 Pure-Rust Mermaid Engine & 7 Export Formats (`mermaid.rs`, `export.rs`)

- **Mermaid Parsing & Rendering (`axiom-shared/src/mermaid.rs`)**: Supports Flowcharts/Graphs (all directions, node shapes, subgraphs, edge labels), Sequence Diagrams (actors, messages, boxes, notes), State, Class, ER, Pie, and Gantt structures—rendered natively in browser via `MermaidSvg` (`crates/axiom-ui/src/components/mermaid_svg.rs`) and inside server-generated PDF documents with XML XSS escaping and multibyte UTF-8 text wrapping.
- **7 Pure-Rust Document Export Formats (`export.rs`)**:
  1. **PDF** (`lopdf` + `ttf-parser`): Embeds UTF-8 Turkish-capable fonts with multi-page pagination, wrapped tables, prefixed long-token wrapping, and inline diagrams.
  2. **DOCX** (`zip` + XML): Standards-compliant OOXML Word packages scrubbing illegal XML 1.0 control characters.
  3. **XLSX** (`rust_xlsxwriter`): Multi-sheet workbooks with column auto-sizing, formatted headers, and formula-injection sanitization.
  4. **HTML**: Clean styled standalone HTML sanitized via `ammonia`.
  5. **Markdown (`.md`)**, **CSV** (RFC 4180 + leading `=`, `+`, `-`, `@` formula neutralization), and **JSON**.

---

## 7. Frontend UX, Criterion Layout Parity, Overlay Layering & Multi-Language (`i18n`) System

### 7.1 Pure-Rust Leptos WebAssembly SPA — 6 Streamlined Routes (`main.rs`, `pages/`)

Simplified from 13 legacy screens into a crisp 6-item Personal Executive Assistant workflow matching the Criterion desktop/mobile shell:

| Route | Component | Purpose & Capabilities |
| :--- | :--- | :--- |
| **`/`**, **`/dashboard`** | `DashboardPage` (**My Day**) | Personal executive cockpit: local date header, overdue & today focus tasks, waiting-on follow-ups, quick-reply email triage cards, 1-click `+ Add Task`, AI Daily Executive Plan (`Plan My Day` + **Send to Telegram**), **View Source Email** modal, and account health cards. |
| **`/inbox`** | `InboxPage` (**Inbox**) | High-speed split-pane (`Split` / `Full` / `Threaded` / `Flat`) mail triage with folder filters (`INBOX`, `Sent`, `Drafts`, `Archived`, `All`), classification/priority filters, Turkish-insensitive search, `j`/`k` navigation, bulk triage bar, pagination, inline **Generate AI Draft** (with tone selector & `Save to Drafts`), remote image unblocking, attachment previews/ZIP download, and slide-over `ComposeDrawer`. |
| **`/actions`** | `ActionsPage` (**Actions**) | Complete task manager split into **Inbound** (extracted/manual todos) and **Outbound** (commitments & waiting-on follow-ups), grouped by `Today` / `Yesterday` / ISO date, with `+ Add Task`, inline status toggles, bulk actions, SLA reminder scheduler modal, and **View Source Email** modal. |
| **`/chat`** | `ChatPage` (**AI Assistant**) | Full-screen multi-session conversational workbench with account scoping, SSE streaming, stop/edit/regenerate/pin controls, rendered Markdown + `MermaidSvg` diagrams, clickable source citations, and session export downloads (`MD`, `PDF`, `DOCX`, `HTML`, `JSON`). |
| **`/accounts`** | `AccountsPage` (**Email Accounts**) | Guided connection manager for IMAP/SMTP, Microsoft Graph (Device Code wizard), Google Gmail (OAuth2), and corporate OWA (`owa_cdp` live browser login), plus per-account `FolderSelectorModal`, sync interval, `two_way_sync`, `auto_draft_replies`, custom AI prompt, and provider override. |
| **`/settings`** | `SettingsPage` (**Settings**) | Criterion left-aligned pill tab layout: **Appearance** (5 self-previewing themes, live language dropdown + Refresh, optional floating AI bubble toggle), **AI Models** (embedded `ProvidersPage` + Ollama/OpenAI/LM Studio/`agy_cli` live model & thinking effort pickers + AI prompts + RAG/SMTP defaults), **Notifications** (Desktop alert permission, Marketing/Newsletter mute, local Quiet Hours start/end & UTC offset, Daily Digest cron, one-click Send Daily Plan Now, Telegram bot setup & test), **Maintenance** (Reply tone/Undo-Send seconds, Requeue Pending AI Jobs, Reindex Hybrid RAG, Full Mail Reset, Admin Stop Server Process), **System Logs** (filterable audit & queue monitor), and **About** (1:1 Criterion layout card: Developer `Yigit Erzin`, GitHub repo, Pure Rust + WASM stack, AI engines, `Apache-2.0` license). |
| `/providers` | Redirect -> `/settings?tab=ai` | Legacy bookmark compatibility redirect. |

### 7.2 Overlay Layering Hierarchy & `Open in Reply` Foreground Guarantee (`index.css`)

All modals, drawers, dropdowns, and live alerts adhere to an explicit z-index hierarchy across `crates/axiom-ui/style/index.css` and `src/` so panels never open obscured behind active backdrops:

| Overlay Layer | Selector / Component | `z-index` | Purpose |
| :--- | :--- | :---: | :--- |
| Standard Dialog / Email Preview Modal | `.modal-backdrop-resp` | `9995` | **View Source Email** modal (on My Day & Actions), SLA modal, Folder Selector, AI Queue Inspector |
| System Security Modals | `ChangePasswordModal`, `ShutdownConfirmModal` | `9999` | Top-priority confirmation/credential dialogs |
| **Slide-Over Compose & Reply Drawer** | `.compose-backdrop` / `.compose-drawer` | **`10005`** | Opens cleanly **in the foreground** over **View Source Email** (`9995`) when clicking **Open in Reply**, **Reply**, **Reply All**, or **Forward**, backed by `-12px 0 36px` elevation shadow |
| `CustomSelect` Dropdown Backing & Menu | `select.rs` fixed backdrop / list | `10015` / `10020` | Renders select menus above both modals and `ComposeDrawer` without clipping inside `overflow: auto` containers |
| Live Notifications & Undo-Send Stack | `.undo-toast-stack`, live email toast (`main.rs`) | **`10030`** | Ensures Undo-Send countdown and live incoming mail alerts stay visible above all drawers & modals |
| Hover Tooltips | `.tooltip .tooltip-text` | `10050` | Crisp top-most hint bubbles |

*(Inside `EmailViewer`, the subject, sender, date, and recipients stack cleanly at full width above classification badges and toolbar pills so long email subjects never squeeze into narrow columns alongside action buttons.)*

### 7.3 Five Visual Themes & Mobile-First Architecture

Persisted in `localStorage` + user SQLite settings (`Settings -> Appearance`) and driven entirely by CSS custom properties (`index.css`, `2,786` lines):
1. **`dark` (Midnight Obsidian)** — Default high-contrast dark palette (`#141414` / `#1f1f1f`)
2. **`light` (Clean Daylight)** — Crisp light workspace (`#f5f5f5` / `#ffffff`)
3. **`solarized-light` (Solarized Light)** — Warm archival parchment palette (`#fdf6e3` / `#073642`)
4. **`solarized-dark` (Solarized Dark)** — Low-glare teal slate palette (`#002b36` / `#93a1a1`)
5. **`colorful` (Colorful)** — Cobalt & semantic badge accents (`#faf9f8` / `#0078d4`)

Responsive CSS collapses the persistent Criterion floating sidebar (`<= 768px`) into a mobile sticky topbar + slide-out drawer while adapting Inbox split-pane and modal headers cleanly for narrow viewports.

### 7.4 Plug-and-Play Multi-Language (`i18n`) System

- **1,065 Verified UI Keys (`langs/en.json`, `langs/tr.json`)**: Enforced on every test run by `crates/axiom-server/tests/i18n_packs.rs`—verifying 100% key parity, matching `{placeholder}` variables across English and Turkish, and ensuring every `tr!` / `i18n.t` / `i18n.tf` call in `crates/axiom-ui/src/` resolves cleanly.
- **Hot Disk Override + Contributor Packs**: `GET /api/i18n/languages` and `GET /api/i18n/packs/{code}` merge embedded `rust-embed` packs with live JSON files in `--langs-dir` (supporting custom locales like `de.json`, `fr.json`, or RTL packs via `_meta.direction: "rtl"`). Users can add or customize packs and click **Refresh** in `Settings -> Appearance` with zero recompilation.
- **Strict Content Isolation**: UI localization translates navigation, buttons, labels, and settings chrome while preserving original email subjects, bodies, attachments, and AI classification/draft languages intact.

---

## 8. Complete Data Model (8 Migrations · 26 Schema Objects) & Full REST API

### 8.1 Database Engine Configuration & Schema Migrations

- **Engine**: Static SQLite 3 via `rusqlite 0.43.0` (`bundled`).
- **Enforced Pragmas (`DbPool::connect`)**: `PRAGMA journal_mode = WAL;`, `PRAGMA foreign_keys = ON;`, `PRAGMA synchronous = NORMAL;`, `busy_timeout(10s)`.
- **Registered Migrations (`001`–`008`)**:
  1. `001_core_identity` (`schema_migrations`, `users`, `user_sessions`, `user_settings`, `audit_logs`)
  2. `002_providers_and_channels` (`llm_providers`, `notification_channels`)
  3. `003_accounts_and_crm` (`email_accounts`, `contacts`, `filter_rules`, `email_templates`)
  4. `004_emails_attachments_actions` (`email_threads`, `emails`, `cas_blobs`, `user_cas_overlays`, `email_attachments`, `outbound_queue`, `action_items`, `sla_reminders`)
  5. `005_rag_and_chat` (`rag_chunks`, `rag_chunks_fts` + insert/delete/update triggers, `chat_sessions`, `chat_messages`, `background_jobs`)
  6. `006_agy_cli_and_thinking_effort` (`llm_providers` rebuild adding `agy_cli` provider support + `thinking_effort` column)
  7. `007_personal_assistant` (`emails.notified_at` + historical `'migrated'` backfill, and `daily_plans`)
  8. `008_calendar_events` (`calendar_events` storing RFC 5545 / RFC 6047 `.ics` meeting invites extracted during ingestion)

### 8.2 Complete SQLite Table & Virtual Table Reference (All 26 Objects)

| # | Table Name | Cols | Primary Key & Key Columns | Functional Purpose |
| :---: | :--- | :---: | :--- | :--- |
| 1 | `schema_migrations` | 3 | `version` (PK), `name`, `applied_at` | Tracks idempotent SQLite schema version history (`1..=7`). |
| 2 | `users` | 8 | `id`, `username` (UNIQUE), `display_name`, `role`, `password_hash`, `settings_json`, `created_at`, `updated_at` | Local RBAC user directory (`admin` / `member` / `viewer`) with `Argon2id` hashes. |
| 3 | `user_sessions` | 8 | `id`, `user_id`, `refresh_token_hash`, `user_agent`, `ip_addr`, `expires_at`, `last_used_at`, `created_at` | Multi-device rotating refresh-token session store; live validated on every JWT request. |
| 4 | `user_settings` | 4 | `(user_id, key)`, `value_json`, `updated_at` | Per-user preferences, prompts, Telegram poll offset, Quiet Hours, timezone offset, and UI theme/language. |
| 5 | `audit_logs` | 7 | `id`, `user_id` (`ON DELETE SET NULL`), `action`, `entity_type`, `entity_id`, `details_json`, `created_at` | Immutable security & activity ledger across auth, settings, sync, sends, resets, and SLA events. |
| 6 | `llm_providers` | 16 | `id`, `user_id`, `name`, `provider_kind` (`ollama`/`lmstudio`/`openai`/`groq`/`together`/`custom`/`agy_cli`), `base_url`, `api_key_enc`, `chat_model`, `vision_model`, `embedding_model`, `thinking_effort`, `is_default`, `temperature`, `timeout_secs`, `max_retries`, timestamps | Per-user configured AI endpoints & Antigravity CLI profiles with encrypted credentials and reasoning effort. |
| 7 | `notification_channels` | 9 | `id`, `user_id`, `kind` (`telegram`/`discord`/`slack`/`webhook`), `name`, `config_enc`, `is_enabled`, `last_tested_at`, `last_error`, `created_at` | AES-256-GCM encrypted bot tokens, chat allowlists, and SSRF-checked webhook endpoints. |
| 8 | `email_accounts` | 20 | `id`, `user_id`, `provider_type` (`imap`/`microsoft`/`google`/`owa_cdp`), `email_address`, `display_name`, `credentials_enc`, `smtp_config_enc`, `selected_folders_json`, `initial_sync_days`, `poll_interval_secs`, `two_way_sync`, `auto_draft_replies`, `custom_prompt`, `llm_provider_id`, `sync_cursor_json`, `is_enabled`, `last_sync_at`, `last_error`, timestamps | Connected email accounts, encrypted OAuth/IMAP secrets, sync cursors, and per-mailbox AI/safety options. |
| 9 | `contacts` | 15 | `id`, `user_id`, `account_id`, `email_address`, `display_name`, `organization`, `policy` (`normal`/`vip`/`summary_only`/`ignored`), `allow_remote_images`, `unsubscribe_url`, `email_count`, `avg_priority`, `last_contacted_at`, `topics_json`, `notes`, `updated_at` | Automatic sender CRM with VIP/ignore triage policies, unsubscribe links, and remote-image trust. |
| 10 | `filter_rules` | 10 | `id`, `user_id`, `account_id`, `priority_order`, `condition_type`, `condition_value`, `action_type`, `action_value`, `is_enabled`, `created_at` | Deterministic pre-AI rule engine for filtering, labeling, or forcing email priority/classification. |
| 11 | `email_templates` | 9 | `id`, `user_id`, `account_id`, `name`, `subject`, `body_markdown`, `shortcut`, timestamps | Reusable response templates and shortcuts for fast composition. |
| 12 | `email_threads` | 13 | `id`, `user_id`, `account_id`, `provider_thread_id`, `subject`, `snippet`, `participant_summary_json`, `message_count`, `unread_count`, `max_priority`, `latest_received_at`, `is_archived`, `updated_at` | Thread rollups recalculated transactionally on message ingest, read toggle, archive, or soft-delete. |
| 13 | `emails` | 38 | `id`, `user_id`, `account_id`, `thread_id`, `provider_message_id`, `internet_message_id`, `in_reply_to`, `references_json`, `folder_name`, `from_address`, `from_name`, `to_json`, `cc_json`, `bcc_json`, `reply_to`, `list_unsubscribe`, `subject`, `snippet`, `body_plain`, `body_html_sanitized`, `has_remote_images`, `is_read`, `is_starred`, `is_archived`, `is_trashed`, `is_sent_by_me`, `received_at`, `classification`, `priority`, `sentiment`, `ai_summary`, `ai_analysis_json`, `draft_reply`, `analysis_status`, `analysis_error`, `has_attachments`, `created_at`, `notified_at` | Master normalized message store with sanitized HTML, AI analysis metadata, reply drafts, soft-delete tombstones (`is_trashed`), and notification dedup (`notified_at`). |
| 14 | `cas_blobs` | 16 | `sha256` (PK), `storage_key`, `byte_size`, `mime_type`, `page_count`, `ocr_status`, `extracted_text`, `original_text`, `ocr_text`, `edited_text`, `anomaly_category`, `anomaly_severity`, `anomaly_reason`, `rotated_pages_json`, timestamps | Shared Content-Addressable Binary store deduplicating identical attachments across messages/users. |
| 15 | `user_cas_overlays` | 6 | `(user_id, sha256)` (PK), `edited_text`, `anomaly_dismissed`, `rotated_pages_json`, `updated_at` | Per-user isolation layer for OCR edits, PDF rotations, and anomaly dismissals on shared CAS hashes. |
| 16 | `email_attachments` | 14 | `id`, `email_id`, `user_id`, `sha256`, `provider_attachment_id`, `original_filename`, `mime_type`, `byte_size`, `content_id`, `is_inline`, `ai_summary`, `replaces_attachment_id`, `superseded_by_id`, `created_at` | Per-email attachment pointers linking filenames and `cid:` inline metadata to `cas_blobs` + rotation replacement chains. |
| 17 | `outbound_queue` | 17 | `id`, `user_id`, `account_id`, `mode`, `in_reply_to_email_id`, `to_json`, `cc_json`, `bcc_json`, `subject`, `body_markdown`, `body_html`, `attachments_json`, `status`, `send_after_at`, `sent_at`, `error_message`, `created_at` | Durable Undo-Send queue (`queued` / `sending` / `sent` / `cancelled` / `failed`) surviving server restarts. |
| 18 | `action_items` | 16 | `id`, `user_id`, `source_type` (`email`/`manual`/etc.), `source_id`, `account_id`, `kind` (`inbound`/`outbound_commitment`/`waiting_followup`), `title`, `details`, `assignee`, `priority`, `status` (`todo`/`done`/`snoozed`), `snooze_until`, `deadline_at`, `completed_at`, timestamps | AI-extracted and manual personal action items with automatic snooze expiration wakeup. |
| 19 | `sla_reminders` | 8 | `id`, `user_id`, `action_item_id`, `email_id`, `remind_at`, `escalated`, `fired_at`, `created_at` | Scheduled follow-up & deadline alerts evaluated by `SlaService` with local-time Quiet Hours suppression. |
| 20 | `rag_chunks` | 16 | `id`, `user_id`, `account_id`, `source_type` (`email`/`attachment`), `source_id`, `email_id`, `chunk_index`, `title`, `sender`, `received_at`, `content_text`, `embedding_model`, `vector_dim`, `vector_f32_le`, `norm`, `created_at` | Embedded vector store partitioned by user, source, and `(embedding_model, vector_dim)` for exact cosine search. |
| 21 | `rag_chunks_fts` | 5 | `chunk_id` (UNINDEXED), `user_id` (UNINDEXED), `title`, `sender`, `content_text` | SQLite FTS5 BM25 full-text virtual index kept in sync via triggers on `rag_chunks`. |
| 22 | `chat_sessions` | 7 | `id`, `user_id`, `title`, `account_scope_id`, `is_pinned`, `created_at`, `updated_at` | Multi-session web & isolated Telegram (`[Telegram] #<chat_id>`) conversations. |
| 23 | `chat_messages` | 11 | `id`, `session_id`, `user_id`, `role`, `content`, `thinking_content`, `tool_calls_json`, `citations_json`, `status`, `is_pinned`, `created_at` | Streaming/completed chat turns storing reasoning traces, invoked tools, and email/attachment citations. |
| 24 | `background_jobs` | 13 | `id`, `user_id`, `job_type`, `priority`, `status`, `payload_json`, `attempts`, `max_attempts`, `run_after_at`, `heartbeat_at`, `error_message`, `created_at`, `updated_at` | Atomic period deduplication & execution lock ledger for Daily/Weekly digests and background jobs. |
| 25 | `daily_plans` | 6 | `(user_id, plan_date)` (PK), `executive_summary`, `blocks_json`, `sent_via_channels`, `generated_at` | Cached AI Daily Executive Schedules aligned with the user's configured local calendar date (`007_personal_assistant`). |
| 26 | `calendar_events` | 14 | `id`, `user_id`, `account_id`, `email_id`, `ics_uid`, `title`, `start_at`, `end_at`, `all_day`, `location`, `organizer`, `status`, timestamps (`UNIQUE(user_id, ics_uid)`) | Extracted `.ics` calendar invites surfaced on **My Day** and injected into AI Daily Plan prompts (`008_calendar_events`). |

### 8.3 Complete REST & WebSocket API Inventory (23 Route Modules under `/api`)

*RBAC Legend: `Public` = no session required; `Auth` = valid authenticated user (`admin`/`member`/`viewer`); `Write` = `admin` or `member` (`Viewer` rejected with `403`); `Admin` = `admin` only.*

| Module | Endpoint(s) | Access | Capability |
| :--- | :--- | :---: | :--- |
| **`mod.rs`** | `GET /api/health`, `GET /api/version` | `Public` | System readiness (SQLite + `migrations >= 7` + onboarding flags) and version/license metadata. |
| **`mod.rs`** | `POST /api/system/shutdown` | `Admin` | Initiates graceful server drain, WAL checkpoint, and process exit. |
| **`auth.rs`** | `GET /api/auth/setup-status`, `POST /api/auth/setup`, `POST /api/auth/login`, `POST /api/auth/refresh`, `POST /api/auth/logout`, `GET /api/auth/me` | `Public` / Session | Initial first-admin bootstrap, `Argon2id` login (`HS256` JWT + refresh cookies), token rotation, and live session check. |
| **`auth.rs`** | `POST /api/auth/change-password`, `GET /api/auth/sessions`, `DELETE /api/auth/sessions/{id}`, `POST /api/auth/stream-ticket` | `Auth` | Self-service password rotation, device session management/revocation, and single-use SSE/WS ticket issuance. |
| **`users.rs`** | `GET / POST /api/users`, `PUT / DELETE /api/users/{id}` | `Admin` | Full user directory management, role assignment, and cascade user deletion. |
| **`settings.rs`** | `GET / PUT /api/settings`, `GET /api/settings/prompts/defaults`, `DELETE /api/settings/prompts/{key}` | `Auth` | User preferences, Quiet Hours, timezone offset, notification toggles, and custom prompt overrides/resets. |
| **`audit.rs`** | `GET /api/audit/logs`, `GET /api/audit/storage-integrity` | `Admin` | Filterable security audit ledger and CAS filesystem vs. SQLite blob integrity checker. |
| **`i18n.rs`** | `GET /api/i18n/packs`, `GET /api/i18n/languages`, `GET /api/i18n/packs/{code}` | `Public` | Lists available built-in + disk language packs and serves normalized JSON packs with path-traversal protection. |
| **`ws.rs`** | `GET /api/ws` | `Auth` (JWT/Ticket) | Scoped WebSocket stream for `ai:queue`, `email:synced`, `email:analyzed`, `notification:email`, `compose:*`, `sla:reminder`. |
| **`providers.rs`** | `GET / POST /api/providers`, `GET /api/providers/health`, `POST /api/providers/discover-models`, `POST /api/providers/model-effort`, `POST /api/providers/pull-model`, `PUT / DELETE /api/providers/{id}`, `POST /api/providers/{id}/test`, `GET /api/providers/{id}/models` | `Auth` (`Write` on mutations) | AI provider CRUD (OpenAI-compat, Ollama, LM Studio, **`agy_cli`**), health probes, live model/effort discovery, and Ollama pulls. |
| **`ai_queue.rs`** | `GET /api/ai/queue`, `POST /api/ai/queue/{taskId}/cancel`, `POST /api/ai/queue/terminate-all`, `POST /api/ai/queue/concurrency` | `Auth` / `Admin` | Inspect active/queued tasks; user/admin cancel; Admin emergency terminate-all & lane concurrency limits (`1..=16`). |
| **`accounts.rs`** | `GET / POST /api/accounts`, `POST /api/accounts/test-credentials`, `POST /api/accounts/auth/microsoft-device-code`, `POST /api/accounts/auth/microsoft-poll`, `POST /api/accounts/auth/gmail-url`, `POST /api/accounts/auth/gmail-exchange`, `PUT / DELETE /api/accounts/{id}`, `POST /api/accounts/{id}/test`, `GET /api/accounts/{id}/folders`, `POST /api/accounts/{id}/sync`, `POST /api/accounts/{id}/owa-login` | `Auth` (`Write` on mutations) | Account setup, OAuth flows, IMAP folder listing, on-demand sync, and interactive OWA CDP login sessions. |
| **`emails.rs`** | `GET /api/emails`, `PATCH /api/emails/bulk`, `POST /api/emails/requeue-pending`, `POST /api/emails/reindex`, `POST /api/emails/reindex-rag`, `GET / DELETE /api/emails/{id}`, `PATCH /api/emails/{id}/read`, `POST /api/emails/{id}/archive`, `GET /api/emails/{id}/attachments/download-all`, `GET /api/emails/{id}/attachments/{attachmentId}/download` | `Auth` (`Write` on mutations) | Search/filter/paginate mail, read/archive/soft-trash, bulk actions, AI requeue, full reset/RAG reindex, single & streaming ZIP attachment downloads. |
| **`threads.rs`** | `GET /api/threads`, `GET /api/threads/{threadId}`, `PATCH /api/threads/{threadId}/read`, `POST /api/threads/{threadId}/archive` | `Auth` (`Write` on mutations) | Threaded inbox view, ordered conversation reconstruction, and atomic thread-wide read/archive mutations. |
| **`attachments.rs`** | `GET /api/attachments/download` (HMAC signed), `GET /api/attachments/{sha256}`, `GET /api/attachments/{sha256}/signed-url`, `GET / PUT /api/attachments/{sha256}/text`, `GET /api/attachments/{sha256}/pages`, `POST /api/attachments/{sha256}/rotate` | Signed / `Auth` | Inline CID signed image fetch, CAS metadata, OCR/edited text overrides, `hayro` page previews, and lossless `lopdf` page rotation. |
| **`compose.rs`** | `POST /api/compose/send`, `POST /api/compose/reply/{emailId}`, `POST /api/compose/forward/{emailId}`, `POST /api/compose/cancel/{pendingId}`, `GET /api/compose/pending`, `POST /api/compose/save-provider-draft/{emailId}`, `POST /api/compose/save-new-draft`, `POST /api/compose/draft` | `Write` | Undo-Send outbound queueing/cancellation, remote provider draft saving, and AI reply draft generation. |
| **`my_day.rs`** | `GET /api/my-day`, `POST /api/my-day/plan` | `Auth` (`Write` for `/plan`) | Wakes expired snoozed tasks, serves personal executive cockpit feed, and generates/caches/sends AI Daily Executive Plan. |
| **`actions.rs`** | `GET / POST /api/actions`, `PATCH / DELETE /api/actions/bulk`, `PATCH / DELETE /api/actions/{id}`, `POST /api/actions/{id}/sla` | `Auth` (`Write` on mutations) | Manual + AI action item management, bulk status changes, and SLA deadline reminder scheduling. |
| **`contacts.rs`** | `GET /api/contacts`, `POST /api/contacts/policy-by-email`, `GET / PATCH /api/contacts/{id}`, `POST /api/contacts/{id}/unsubscribe`, `DELETE /api/contacts/{id}/purge` | `Auth` (`Write` on mutations) | Sender CRM directory, 1-click case-insensitive VIP/Mute upsert + clutter auto-archive, SSRF-checked unsubscribe, and GDPR/atomic purge. |
| **`rules.rs`** | `GET / POST /api/rules`, `PUT / DELETE /api/rules/{id}` | `Auth` (`Write` on mutations) | Deterministic pre-filter rule CRUD evaluated ahead of LLM inference. |
| **`templates.rs`** | `GET / POST /api/templates`, `PUT / DELETE /api/templates/{id}` | `Auth` (`Write` on mutations) | Reusable Markdown compose templates and keyboard shortcuts. |
| **`channels.rs`** | `GET / POST /api/channels`, `PUT / DELETE /api/channels/{id}`, `POST /api/channels/{id}/test` | `Auth` (`Write` on mutations) | Telegram, Discord, Slack, and generic webhook configuration with secret masking (`••••`) and SSRF checks. |
| **`stats.rs`** | `GET /api/stats`, `GET /api/stats/dashboard` | `Auth` | User-scoped email, priority, failure, and overdue action analytics (`dailyVolume` backfill). |
| **`chat.rs`** | `GET / POST /api/chat`, `GET /api/chat/search`, `GET /api/chat/document/{docId}`, `GET /api/chat/stream/{messageId}`, `DELETE /api/chat/message/{messageId}`, `GET / PUT / DELETE /api/chat/{id}`, `POST /api/chat/{id}/message`, `POST /api/chat/{id}/message/{messageId}/stop`, `POST /api/chat/{id}/message/{messageId}/regenerate`, `POST /api/chat/{id}/message/{messageId}/edit`, `POST /api/chat/{id}/message/{messageId}/pin`, `POST /api/chat/{id}/truncate`, `GET /api/chat/{id}/export/{format}` | `Auth` (`Write` on mutations) | Multi-session 18-tool agentic RAG chat, SSE token streaming, mid-stream stop, regenerate/edit/pin/branch, export, and generated-document download. |
| **`reports.rs`** | `GET /api/reports/export` | `Auth` | Pure-Rust portfolio intelligence exports (`pdf`, `docx`, `xlsx`, `html`, `md`, `csv`, `json`). |

---

## 9. Security, Cryptography, SSRF Protection, RBAC & Data Lifecycle

### 9.1 Three-Tier Role-Based Access Control (RBAC) Matrix

| Capability | `Admin` | `Member` | `Viewer` |
| :--- | :---: | :---: | :---: |
| Browse My Day, Inbox, Actions, Chats, Accounts, Stats, Reports | Yes | Yes | Yes (Read-Only) |
| Generate AI Drafts, Compose/Send, Triage Mail & Actions, Write Chat Tools | Yes | Yes | Blocked (`403 Forbidden`) |
| Configure Personal Email Accounts, AI Providers, Telegram/Webhooks | Yes | Yes | Blocked (`403 Forbidden`) |
| Re-index / Reset Own Mail Corpus | Yes | Yes | Blocked (`403 Forbidden`) |
| Manage Users (`GET/POST/PUT/DELETE /api/users`) | **Yes** | No | No |
| Global AI Queue Control (`terminate-all`, global lane `concurrency`) | **Yes** | Own Tasks Only | No |
| Inspect Audit Logs & Storage Integrity (`/api/audit/*`) | **Yes** | No | No |
| Trigger Graceful Server Shutdown (`POST /api/system/shutdown`) | **Yes** | No | No |

### 9.2 Cryptographic Controls & Session Integrity (`crypto.rs`, `middleware/auth.rs`)

- **Password Storage**: Uses **Argon2id** (`argon2 0.5`) with per-user OS-CSPRNG cryptographic salts; passwords require `>= 8` characters.
- **At-Rest Vault (`AES-256-GCM`)**: Automatically generates and restricts (`0600` on Unix) a 32-byte key at `data/.master.key` unless supplied externally via `ENCRYPTION_KEY` (hex or Base64). Stored format is `base64(iv_12):base64(tag_16):base64(ciphertext)` sealing IMAP/SMTP passwords, OAuth refresh tokens, LLM API keys, Telegram bot tokens, and webhook URLs.
- **Domain-Separated Subkeys**: Uses `HMAC-SHA256` + `zeroize` over the master key (or `JWT_SECRET` override) to derive separate signing keys for `HS256` JWTs (`24h` TTL) and inline/media download tokens.
- **Stateful Refresh Tokens & Single-Use Stream Tickets**: Access JWTs include session ID `sid`, validated live against SQLite `user_sessions`; refresh tokens (`7` day TTL) rotate hashes on use, and WebSocket/SSE connections accept short-lived single-use tickets rather than embedding long-lived bearer tokens in query logs.
- **Race-Safe Setup (`POST /api/auth/setup`)**: Uses atomic `TransactionBehavior::Immediate` checks so concurrent initial setup requests never create duplicate admins (`409 Conflict`).

### 9.3 SSRF Guard, CRLF Defense & Secret Masking (`ssrf.rs`, `webhooks.rs`)

- **DNS & IPv4/IPv6 SSRF Firewall**: Rejects non-HTTP(S) schemes, embedded credentials (`user:pass@host`), loopback (`127.0.0.0/8`, `::1`), RFC 1918 private subnets, carrier-grade NAT, link-local / cloud metadata endpoints (`169.254.169.254`), and resolves hostnames prior to connection to block DNS rebinding and unsafe redirects across AI provider URLs, webhooks, and `List-Unsubscribe` requests (`AXIOM_TEST_ALLOW_LOOPBACK_URLS` only unlocks localhost in test harnesses).
- **Secret Redaction**: Masking filters strip Telegram `botToken`s and secret webhook path segments into `••••` previews before persisting `last_error`, writing `audit_logs`, or returning HTTP responses.

---

## 10. Build, Cross-Platform Packaging, CLI Operations & Automated Verification

### 10.1 Building from Source (Linux & Windows Single-Binary)

Prerequisites: Rust toolchain (`rustup`, `cargo`, `rustc`), `wasm32-unknown-unknown` target (`rustup target add wasm32-unknown-unknown`), and Trunk (`cargo install trunk`).

**Linux (`x86_64-unknown-linux-gnu` — uses `rustls` + `ring`)**:
```bash
cd crates/axiom-ui && trunk build --release && cd ../..
cargo build --release -p axiom-server
# Output: target/release/axiom-server
```

**Windows (`x86_64-pc-windows-msvc` — static CRT `+crt-static` + Win32 SChannel `native-tls`)**:
```powershell
cd crates\axiom-ui
trunk build --release
cd ..\..
cargo build --release --target x86_64-pc-windows-msvc -p axiom-server
# Output: target\x86_64-pc-windows-msvc\release\axiom-server.exe
```

### 10.2 CLI Flags & Environment Variables

| CLI Flag | Env Var | Default | Behavior |
| :--- | :--- | :--- | :--- |
| `--port <u16>` | `PORT` | `3000` | HTTP & WebSocket bind port (`0.0.0.0:<port>`). |
| `--data-dir <path>` | `DATA_DIR` | `data` | Persistent SQLite DB, `.master.key`, `storage/` CAS vault, `browser-profiles/`, `.tessdata/`. |
| `--langs-dir <path>` | `LANGS_DIR` | `langs` | External JSON localization directory overriding/extending embedded `en.json` / `tr.json`. |
| `--open` | — | `false` | Launches `http://127.0.0.1:<port>` in the default browser on boot. |
| — | `ENCRYPTION_KEY` | Auto `data/.master.key` | Optional 32-byte master encryption key override (64-char hex or Base64). |
| — | `JWT_SECRET` | Derived via HMAC | Optional signing secret override (`>= 16` bytes recommended). |
| — | `GMAIL_REDIRECT_URI` | Auto local URI | Optional override for Gmail OAuth2 redirect callback URL. |
| — | `TESSERACT_PATH` | Auto-discovered | Optional path to `tesseract` / `tesseract.exe` binary. |
| — | `TESSDATA_PREFIX` | `data/.tessdata` / OS | Directory holding `eng.traineddata`, `tur.traineddata`, and optional `osd.traineddata`. |
| — | `RUST_LOG` | `axiom_server=info,tower_http=info` | Structured tracing verbosity filter. |

### 10.3 Release Artifacts Inventory (`releases/v0.1.0-alpha/`)

`releases/v0.1.0-alpha/` archives the initial standalone alpha distribution packages alongside checksum verification (`SHA256SUMS.txt`):
- `axiom-v0.1.0-alpha-linux-x86_64` (`63.4 MB` standalone binary) + `axiom-v0.1.0-alpha-linux-x86_64.tar.gz` (`30.6 MB`)
- `axiom-v0.1.0-alpha-windows-x86_64.exe` (`50.7 MB` standalone Windows binary) + `axiom-v0.1.0-alpha-windows-x86_64.zip` (`27.9 MB`)
- `axiom-v0.1.0-alpha-source.tar.gz` / `.zip`, `README.md`, `RELEASE_NOTES.md`, and `SHA256SUMS.txt`
*(After subsequent UI/Personal Assistant upgrades and `/plan-audit`, the latest recompiled single binary resides at `target/release/axiom-server`.)*

### 10.4 Automated Rust & E2E Test Suites (**108 Workspace Tests** + **300 E2E Tests**)

Run after final audit edits with **0 clippy warnings (`-D warnings`)** and **108/108 passing tests**:

```bash
cd crates/axiom-ui && trunk build --release && cd ../..
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- **Unit Suites (`25` tests)**: `axiom-shared` (`13` tests covering DTO camelCase contracts, 5 default prompts, Turkish search folding & subject normalization, Mermaid parser/XSS/SVG layout) + `axiom-server` lib tests (`12` tests covering CAS zip safety, RAG Turkish NFC chunking & FTS5 sanitization, URL normalization, HTML sanitizer XSS/CID rewriting, TIFF overflow safety, midnight-wrap digest cron, and chat citation merging).
- **14 Backend Integration Suites (`83` tests)**:
  - `i18n_packs.rs` (`2`): 1,018-key EN/TR parity, placeholder parity, UI key coverage, contributor hot discovery & traversal rejection.
  - `phase1_crypto_auth.rs` (`6`), `phase1_db.rs` (`3`), `phase1_ssrf_audit_ws.rs` (`4`): `Argon2id` / `AES-256-GCM` / signed URLs, 409 setup race, migrations `001`–`007` + full-graph FK cascades (including `daily_plans`), SSRF & audit/WS scoping.
  - `phase2_ai_rag.rs` (`10`), `phase2_storage_ocr_parsers.rs` (`14`): AI Queue preemption/cancellation, model coexistence, hybrid RAG + attachment relinking, CAS dedup, Office/ODF/OLE2 parsing, zip-bomb rejection, `hayro` rendering, and Vision OCR fallback.
  - `phase3_connectors.rs` (`6`), `phase3_outbound_crm.rs` (`2`), `phase3_pipeline_html.rs` (`6`): IMAP/Gmail/MS Graph/OWA CDP connectors, Undo-Send durability + `409 Conflict`, CRM unsubscribe & atomic purge, rules/VIP/tombstone exclusion, CSS/HTML XSS hardening.
  - `phase4_chat_sse.rs` (`8`), `phase4_exports.rs` (`9`): SSE catch-up & mid-stream stop, 18 agentic tools + XML fallback, tombstone exclusion, UTF-8 Turkish PDF/DOCX/XLSX/HTML/CSV export verification.
  - `phase5_actions_sla.rs` (`3`), `phase5_notifications.rs` (`7`), `phase5_ops_stats_reindex.rs` (`3`): Action Hub CRUD, sub-second SLA supervisor + local Quiet Hours, Telegram fail-closed 12 commands + 9 callbacks, **My Day** manual task + snooze wakeup + marketing mute + `notified_at` dedup, atomic RAG reindex, and storage integrity checks.
- **Independent Opaque-Box E2E Suite (`e2e/`, `300` tests across Tiers 1–5)**: Spins up the compiled binary (`AXIOM_BIN=./target/release/axiom-server`) against full mock IMAP/SMTP, OAuth, CDP, LLM, and Telegram servers.

---

## 11. Ready-to-Use Synthesis Blueprints for Gemini & Executive FAQ

### 11.1 Executive One-Pager & Presentation Blueprint

- **Headline & Tagline**: *Axiom — Your Sovereign, Single-Binary Personal Executive Assistant for Email Intelligence, Automated Triage & Daily Focus (100% Pure Rust).*
- **The Problem (3 lines)**: Professionals spend hours sorting across disparate work and personal inboxes (`IMAP`, `Gmail`, `M365`, `OWA`), manually extracting action items, dodging marketing noise, and hesitating to paste confidential mail into external SaaS bots.
- **The Solution (4 Pillars)**:
  1. **Direct Universal Connectivity**: Native `IMAP/SMTP`, `Microsoft Graph`, `Gmail OAuth2`, and corporate `OWA CDP` in one encrypted vault.
  2. **Personal Executive Pipeline**: Analyzes every incoming/sent mail into action items, deadline reminders, AI reply drafts, and live Telegram/Desktop notifications without marketing clutter.
  3. **My Day Planner & 18-Tool Agent**: Generates an adaptive daily focus schedule (`My Day` / Telegram `/plan`) alongside an 18-tool hybrid RAG assistant (`SQLite FTS5` + `f32` vectors).
  4. **Zero-Dependency Portability**: One compiled ~50–63 MB binary on Linux and Windows with bundled SQLite, pure-Rust PDF/Office/OCR pipelines, and local `Ollama`/`LM Studio`/`agy_cli` AI support.
- **Verified Engineering Strip**: `82,323` lines of Pure Rust · `7` SQLite migrations (`25` tables/views) · `23` REST/WS modules · `18` agentic tools · `7` export formats · `5` UI themes · `1,018` EN/TR localization keys · `108` passing workspace tests.

### 11.2 High-Impact Technical & Security FAQ (12 Definitive Q&As)

1. **Q: Does Axiom ever require sending private emails to third-party cloud SaaS servers?**  
   **A:** No. All mailboxes, OAuth secrets, SQLite FTS5 + vector embeddings, CAS binaries, and audit logs live strictly inside the local `--data-dir`. You can point Axiom exclusively at local Ollama or LM Studio servers (or local sandboxed `agy_cli`) with zero telemetry or cloud SaaS lock-in.

2. **Q: How does Antigravity CLI (`agy_cli`) integrate safely as an AI provider?**  
   **A:** Unlike static hardcoded presets, `AgyCliService` discovers live models via `agy models` and queries real thinking/effort tiers (`low`, `medium`, `high`, `xhigh`, `max`) via `agy -p "/effort"`. Every call executes inside an ephemeral temp sandbox whose locked-down settings deny all `read_file`, `write_file`, `command`, URL, and MCP permissions and set `historySize: 0`.

3. **Q: How does Axiom prevent notification floods when syncing thousands of old emails?**  
   **A:** Migration `007_personal_assistant.sql` marks existing historical records as `'migrated'`, while `emails.notified_at` records each dispatched/filtered alert atomically so messages are never double-notified. Non-spam new mail alerts trigger desktop popups and Telegram actions, while `'marketing'` and `'newsletter'` mail stays muted by default (unless sent by a `vip` contact).

4. **Q: What happens to Telegram alerts and SLA reminders during Quiet Hours?**  
   **A:** Desktop toast notifications and SLA alarms respect `quietHoursStart..quietHoursEnd` evaluated in your configured local timezone (`timezoneOffsetMinutes`, default `+180` TRT), supporting overnight wrap ranges like `23:00–07:00`. Telegram email notifications are delivered **silently** (`disable_notification: true`) so overnight arrivals are waiting in the morning without waking you.

5. **Q: Can clicking Read, Archive, or Delete inside Axiom unexpectedly alter my remote mailbox?**  
   **A:** Never unless explicitly enabled. Every connected account defaults `two_way_sync = false`. When soft-deleting an email locally, `is_trashed = 1` acts as a sync tombstone so subsequent IMAP/Graph/Gmail polls never re-import the deleted message, while cleaning open `todo` actions and stale RAG vectors.

6. **Q: How does Undo-Send guarantee safety if I close the browser tab or restart the server?**  
   **A:** Every outgoing email, reply, or forward is persisted durably in SQLite `outbound_queue` with `send_after_at = now + undo_send_seconds` (default `5s`). Cancelling via UI or `POST /api/compose/cancel/{pendingId}` atomically aborts queued items before dispatch starts (or returns `409 Conflict` once actively sending). If the server restarts mid-countdown, the background dispatcher resumes pending rows cleanly.

7. **Q: How does Axiom prevent concurrent AI jobs from exhausting local VRAM/GPU?**  
   **A:** All LLM generations, embeddings, and vision OCR jobs funnel through the 3-lane `AiQueueService` (`Generation: 1`, `Embedding: 2`, `OcrVision: 1` by default, tunable live `1..=16`). Interactive chat/search (`High` priority) jumps ahead of background batch analysis and RAG indexing, and any task supports cooperative `CancellationToken` interruption.

8. **Q: How are compressed attachments, Excel spreadsheets, legacy `.doc`/`.msg` files, and scanned PDFs handled without Docker or Python?**  
   **A:** `ParserService` and `OcrService` read PDFs (`lopdf`/`pdf-extract`/`hayro`), OOXML (`.docx`/`.xlsx`/`.pptx`), ODF (`.odt`/`.ods`/`.odp`), legacy OLE2 binaries (`.doc`/`.xls`/`.ppt`/`.msg` with Turkish `WINDOWS_1254`), `.eml`, `.rtf`, and `.zip` purely in Rust, pairing optional portable `tesseract` (`eng`/`tur`/`osd`) with automatic `OcrVision` LLM fallback for scanned/garbled pages.

9. **Q: What happens when clicking *Generate AI Draft* and *Open in Reply* inside *View Source Email*?**  
   **A:** *Generate AI Draft* runs the user's selected tone (`Professional`, `Friendly`, `Brief`, `Detailed`) through `AiService` and displays the editable draft immediately inside `EmailViewer` (with 1-click *Save to Drafts* to push to the mail provider). Clicking *Open in Reply* launches `ComposeDrawer` cleanly in the foreground (`z-index: 10005` over `.modal-backdrop-resp`'s `9995`), pre-populated with recipient, subject, and draft body.

10. **Q: Does Axiom need an external vector database like Qdrant or Postgres/pgvector?**  
    **A:** No. Hybrid RAG runs natively inside the bundled SQLite database: normalized `f32` embedding vectors stored in `rag_chunks` combined via Reciprocal Rank Fusion (`RRF_K = 60.0`) with SQLite FTS5 BM25 keyword search (`rag_chunks_fts`), isolated by `user_id` and `(embedding_model, vector_dim)`.

11. **Q: How does multi-language (`i18n`) customization work without recompiling Rust?**  
    **A:** All `1,018` UI keys live in `langs/en.json` and `langs/tr.json` embedded in the binary and overrideable via `--langs-dir`. Adding a new language (e.g., `de.json`) or tweaking wording requires only placing a JSON file in `langs/` and clicking **Refresh** in *Settings → Appearance*. Automated tests verify 100% key and `{placeholder}` parity across shipped packs.

12. **Q: How is build and behavioral correctness verified before release?**  
    **A:** Every build runs `trunk build --release` for the WASM UI, `cargo clippy --workspace --all-targets -- -D warnings` (enforcing zero warnings across all source and test targets), `cargo test --workspace` (`108/108` unit and integration tests covering SQLite migrations/cascades, crypto, SSRF, parsers/OCR, connectors, Undo-Send, 18-tool agentic SSE chat, 7 exports, Telegram bot, SLA, **My Day**, and `i18n`), plus the separate 300-test opaque-box `e2e/` harness.
