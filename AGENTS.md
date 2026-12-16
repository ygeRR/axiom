---
description: Critical architectural invariants for Axiom (assistant-rust), including single-GPU local AI (LM Studio / Ollama) VRAM scheduling and zero-migration constraints.
---

# Axiom (`assistant-rust`) Engineering Rules & Regression Memory

## 1. Local Single-GPU AI Scheduling — NEVER Interleave Distinct Models (VRAM Thrashing Bug)

When targeting a local single-server inference provider (**LM Studio** or **Ollama**), chat (`chat_model`), vision (`vision_model`), and RAG embeddings (`embedding_model`) often configure **distinct models** sharing **one physical GPU VRAM pool** (with LM Studio JIT Auto-Evict unloading whatever model was previously resident).

**Mandatory Invariants (Never Violate):**
1. **Strict Phase Draining (`Foreground -> Background Embeddings`)**:
   - Background RAG embedding jobs (`QueueLane::Embedding` with `TaskPriority::Background`) MUST NEVER promote or execute while ANY foreground pipeline work (`reserved_foreground_work > 0`, `QueueLane::OcrVision`, or `QueueLane::Generation`) is active or queued.
   - Always reserve a `ForegroundWorkGuard` (`ai_queue.reserve_foreground_work()`) **synchronously before spawning** batch analysis tasks (so pre-LLM DB reads do not leave an empty-queue microsecond gap where background embeddings sneak in first), and release it only after LLM analysis + auto-drafting finish.
   - Violating this causes every wave of `N` parallel Generation tasks (`N = 1, 2, 4...`) to trigger background `/v1/embeddings`, which unloads the LLM from VRAM and reloads it on the next wave — an endless unload/reload ping-pong loop every `N` tasks.
2. **Per-Host Local Model Affinity (`LocalModelAffinityCoordinator`)**:
   - On `ProviderKind::Lmstudio` and `ProviderKind::Ollama`, parallel requests for the **same `(native_base, model_id)`** MUST share the host concurrently (`in_flight > 1`), whereas requests for a **different `model_id`** on the same `native_base` MUST wait until `in_flight == 0` and drain sticky same-model waiters at equal priority before switching models.
   - Never fire an HTTP request for `model_B` while `model_A` has requests in-flight on the same local host; LM Studio will evict `model_A` mid-generation and fail active requests with `HTTP 400: {"error":"Model is unloaded."}` or `503 server is shutting down`.
3. **Single-Flight Model Loading & Complete Unloaded-Error Detection**:
   - Concurrent workers hitting an unloaded LM Studio model MUST single-flight `POST /api/v1/models/load` per `(native_base, model_id)` (checking `last_loaded_at >= attempt_started`) so `N` parallel workers never issue `N` duplicate load calls.
   - `is_lmstudio_model_unloaded_error` MUST match `"unloaded"` (for LM Studio's `HTTP 400: {"error":"Model is unloaded."}`) in addition to `"no model loaded"`, `"not loaded"`, `"model_not_found"`, and `"failed to load model"`.

## 2. Project Boundaries, Release Builds & Verification

- **Linux-Only Release Builds by Default**: **NEVER** build Windows release binaries (`cargo xwin` / `.exe` / Windows `.zip`) unless the user explicitly asks for a Windows build. Only build and update Linux release artifacts (`cargo build --release -p axiom-server`).
- Sibling reference repositories (`../criterion_rust/` and `../assistant/`) are strictly **READ-ONLY**.
- Never overwrite user `data/` directories inside `releases/` when rebuilding or updating release binaries; use atomic temp-file + rename replacement for `axiom-server` and `langs/`.
- Keep all `i18n.t("...")`, `i18n.tf("...", ...)`, `tr!(i18n, "...")`, and `trf!(i18n, "...", ...)` calls with the string literal on the same line immediately after the opening parenthesis so `crates/axiom-server/tests/i18n_packs.rs` validates 100% of UI translation keys.
