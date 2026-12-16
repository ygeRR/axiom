# Contributing to Axiom

Thank you for your interest in contributing to **Axiom**!

## Contributor Licensing (Apache License 2.0, Section 5)

Axiom is licensed under the **Apache License, Version 2.0** (see [`LICENSE`](./LICENSE), [`NOTICE`](./NOTICE), and [`THIRD_PARTY_LICENSES.md`](./THIRD_PARTY_LICENSES.md)).

By submitting a pull request, patch, language pack, documentation update, or other contribution to this repository, you confirm that under **Section 5 of the Apache License, Version 2.0** (*Submission of Contributions*), any contribution intentionally submitted for inclusion in Axiom by you shall be licensed under the terms and conditions of the Apache License, Version 2.0, without any additional terms or conditions.

## Data Privacy, Security & Hygiene Rules

Because Axiom processes personal and institutional emails, attachments, and credentials, **strictly observe the following rules before committing or opening a pull request**:

1. **Zero Real Emails, Attachments, or Personal Data:** Never commit real email exports (`.eml`, `.msg`), PDFs, Office files (`*.pdf`, `*.docx`, `*.xlsx`), real contacts, institutional domains, or personal identifiable information (PII). Use strictly synthetic fixtures (`example.com` / `example.org`) in automated tests.
2. **Zero Databases, Keys, or Runtime Storage:** Never commit SQLite databases (`*.db`, `*.db-wal`, `*.db-shm`), `.master.key`, Content-Addressable Storage (`data/storage/`), CDP browser profiles (`browser-profiles/`), or OCR language model weights (`data/.tessdata/`).
3. **Zero Secrets or Private Network Endpoints:** Never commit API keys, OAuth client secrets, JWT secrets, Telegram bot tokens, passwords, `.env` files, private LAN / VPN / Tailscale IP addresses (`10.x.x.x`, `100.64.x.x`–`100.127.x.x`, `192.168.x.x`), personal tunnel domains, or local home directory paths. Always use `127.0.0.1` / `localhost` or RFC 5737 documentation test addresses (`192.0.2.x`, `198.51.100.x`, `203.0.113.x`) in examples and tests.
4. **Pure-Rust Dependencies & License Compatibility:** All newly introduced Cargo crates must be compatible with **Apache License 2.0** (permissive SPDX licenses such as `Apache-2.0`, `MIT`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `BSL-1.0`, `Unicode-3.0`, or unmodified file-level `MPL-2.0` documented in [`THIRD_PARTY_LICENSES.md`](./THIRD_PARTY_LICENSES.md)). Strong copyleft licenses (`GPL-*`, `AGPL-*`, `SSPL`) and native OpenSSL/`aws-lc` build dependencies are not permitted.

## Development & Verification Checklist

Before submitting a pull request:

1. **Internationalization (`langs/`):** Every user-facing string in `crates/axiom-ui` must go through the `i18n` system (`tr!` / `trf!` / `i18n.t` / `i18n.tf` with the key literal on the same line immediately after `(`) with 100% key and `{placeholder}` parity across [`langs/en.json`](./langs/en.json) and [`langs/tr.json`](./langs/tr.json) (see [`langs/README.md`](./langs/README.md)).
2. **Build WebAssembly UI:**
   ```bash
   (cd crates/axiom-ui && trunk build)
   ```
3. **Run Clippy & Full Workspace Tests:**
   ```bash
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
