# Third-Party Licenses & Notices

**Axiom** is licensed under the **Apache License, Version 2.0** (see [`LICENSE`](./LICENSE) and [`NOTICE`](./NOTICE)).

This document summarizes the licenses and required attribution notices for all third-party crates, bundled libraries, and embedded assets used by Axiom (audited across `611` transitive workspace crates on Linux, Windows, and WebAssembly, plus `311` crates in the standalone `e2e/` test suite). Axiom contains **zero** strong-copyleft (`GPL`-only, `AGPL`, `LGPL`-only, or `SSPL`) dependencies.

---

## 1. Weak File-Level Copyleft Crates (`MPL-2.0`) — Source Availability Notice

Axiom links the following **unmodified** Mozilla Public License 2.0 (`MPL-2.0`) crates as part of a *Larger Work* under MPL-2.0 Section 3.3:

| Crate | Version | License | Scope | Upstream Source Code |
|---|---|---|---|---|
| `cssparser` | `0.38.0` | `MPL-2.0` | Runtime (`axiom-server` via `ammonia`) | https://github.com/servo/rust-cssparser · https://crates.io/crates/cssparser/0.38.0 |
| `dtoa-short` | `0.3.5` | `MPL-2.0` | Runtime (`axiom-server` via `ammonia` → `cssparser`) | https://github.com/upsuper/dtoa-short · https://crates.io/crates/dtoa-short/0.3.5 |
| `option-ext` | `0.2.0` | `MPL-2.0` | Compile-time proc-macro only (`rust-embed-impl`) | https://github.com/soc/option-ext · https://crates.io/crates/option-ext/0.2.0 |

These crates are distributed unmodified under the terms of the **Mozilla Public License, v. 2.0** (https://mozilla.org/MPL/2.0/). Their source code is publicly available at the upstream repositories and crates.io links above.

---

## 2. Dual/Multi-Licensed Dependencies (Permissive Election)

Where an upstream dependency offers a choice of licenses, Axiom uses and redistributes it under the permissive **`Apache-2.0`** option:

| Crate | Version | Upstream SPDX Expression | Elected License | Source |
|---|---|---|---|---|
| `self_cell` | `1.3.0` | `Apache-2.0 OR GPL-2.0-only` | `Apache-2.0` | https://github.com/Voultapher/self_cell |
| `r-efi` | `5.3.0`, `6.0.0` | `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | `Apache-2.0` | https://github.com/r-efi/r-efi (UEFI target-only) |

---

## 3. Embedded Non-Crate Assets & Special Notices

### DejaVu Fonts (`DejaVuSans.ttf`, `DejaVuSans-Bold.ttf`, `DejaVuSansMono.ttf`)
Embedded into `axiom-server` for pure-Rust UTF-8 Turkish PDF generation. Licensed under the **Bitstream Vera Fonts License**, **Arev Fonts License**, and **AMSFonts License** (DejaVu modifications are in the Public Domain).
- Full verbatim font copyright and license notice: [`crates/axiom-server/assets/fonts/LICENSE.txt`](./crates/axiom-server/assets/fonts/LICENSE.txt)
- Key conditions: copyright/trademark/permission notices must be retained in distributions; fonts may be distributed as part of a larger software package but may not be sold standalone; modified fonts must be renamed away from "Bitstream", "Vera", "Tavmjong Bah", and "Arev".

### `*ring*` (`ring 0.17.14`) — `Apache-2.0 AND ISC`
Used by `rustls` / `reqwest` on non-Windows targets (https://github.com/briansmith/ring).
- Copyright 2015–2025 Brian Smith (ISC License) and BoringSSL / OpenSSL contributors (`Apache-2.0` and `ISC` notices per upstream `LICENSE`, `LICENSE-other-bits`, and `LICENSE-BoringSSL`).

### `webpki-root-certs` (`1.0.12`) — `CDLA-Permissive-2.0`
Mozilla root CA bundle provided under the Community Data License Agreement – Permissive, Version 2.0 (https://github.com/rustls/webpki-roots).

### Bundled SQLite (`rusqlite 0.43.0` / `libsqlite3-sys 0.40.0`)
- SQLite C amalgamation: **Public Domain** (https://www.sqlite.org/copyright.html).
- Rust bindings (`rusqlite`, `libsqlite3-sys`): **MIT License** (https://github.com/rusqlite/rusqlite).

### Unicode Character Data (`Unicode-3.0`)
Transitive `icu_*` and `unicode-*` crates include Unicode Character Database tables under the **Unicode License v3 (`Unicode-3.0`)** (https://www.unicode.org/license.txt).

### Optional Tesseract OCR Traineddata Models (`.tessdata`)
Release archives optionally bundle `eng.traineddata`, `tur.traineddata`, and `osd.traineddata` from https://github.com/tesseract-ocr/tessdata under the **Apache License, Version 2.0**.

---

## 4. Direct Workspace Dependencies

All direct dependencies of `axiom-shared`, `axiom-server`, and `axiom-ui` (per `Cargo.lock`):

| Crate | Version | SPDX License | Repository / Homepage |
|---|---|---|---|
| `aes-gcm` | `0.10.3` | `Apache-2.0 OR MIT` | https://github.com/RustCrypto/AEADs |
| `ammonia` | `4.2.6` | `MIT OR Apache-2.0` | https://github.com/rust-ammonia/ammonia |
| `anyhow` | `1.0.105` | `MIT OR Apache-2.0` | https://github.com/dtolnay/anyhow |
| `argon2` | `0.5.3` | `MIT OR Apache-2.0` | https://github.com/RustCrypto/password-hashes/tree/master/argon2 |
| `async-imap` | `0.10.4` | `MIT OR Apache-2.0` | https://github.com/async-email/async-imap |
| `async-trait` | `0.1.92` | `MIT OR Apache-2.0` | https://github.com/dtolnay/async-trait |
| `axum` | `0.8.9` | `MIT` | https://github.com/tokio-rs/axum |
| `axum-extra` | `0.12.6` | `MIT` | https://github.com/tokio-rs/axum |
| `base64` | `0.22.1` | `MIT OR Apache-2.0` | https://github.com/marshallpierce/rust-base64 |
| `calamine` | `0.38.0` | `MIT` | https://github.com/tafia/calamine |
| `cfb` | `0.16.0` | `MIT` | https://github.com/mdsteele/rust-cfb |
| `chrono` | `0.4.45` | `MIT OR Apache-2.0` | https://github.com/chronotope/chrono |
| `clap` | `4.6.10` | `MIT OR Apache-2.0` | https://github.com/clap-rs/clap |
| `cookie` | `0.18.3` | `MIT OR Apache-2.0` | https://github.com/SergioBenitez/cookie-rs |
| `encoding_rs` | `0.8.44` | `(Apache-2.0 OR MIT) AND BSD-3-Clause` | https://github.com/hsivonen/encoding_rs |
| `futures-util` | `0.3.34` | `MIT OR Apache-2.0` | https://github.com/rust-lang/futures-rs |
| `gloo-net` | `0.6.0` | `MIT OR Apache-2.0` | https://github.com/rustwasm/gloo |
| `gloo-timers` | `0.3.0` | `MIT OR Apache-2.0` | https://github.com/rustwasm/gloo/tree/master/crates/timers |
| `hayro` | `0.9.0` | `Apache-2.0 OR MIT` | https://github.com/LaurenzV/hayro |
| `hex` | `0.4.3` | `MIT OR Apache-2.0` | https://github.com/KokaKiwi/rust-hex |
| `hmac` | `0.12.1` | `MIT OR Apache-2.0` | https://github.com/RustCrypto/MACs |
| `html2text` | `0.14.4` | `MIT` | https://github.com/jugglerchris/rust-html2text/ |
| `image` | `0.25.10` | `MIT OR Apache-2.0` | https://github.com/image-rs/image |
| `ipnet` | `2.12.3` | `MIT OR Apache-2.0` | https://github.com/krisprice/ipnet |
| `js-sys` | `0.3.107` | `MIT OR Apache-2.0` | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/js-sys |
| `jsonwebtoken` | `12.0.0` | `MIT` | https://github.com/Keats/jsonwebtoken |
| `ksni` | `0.3.9` | `Unlicense` | https://github.com/iovxw/ksni *(Linux tray)* |
| `leptos` | `0.8.23` | `MIT` | https://github.com/leptos-rs/leptos |
| `leptos_router` | `0.8.17` | `MIT` | https://github.com/leptos-rs/leptos |
| `lettre` | `0.11.25` | `MIT` | https://github.com/lettre/lettre |
| `lopdf` | `0.47.0` | `MIT` | https://github.com/J-F-Liu/lopdf |
| `mail-parser` | `1.0.4` | `Apache-2.0 OR MIT` | https://github.com/stalwartlabs/mail-parser |
| `mime_guess` | `2.0.5` | `MIT` | https://github.com/abonander/mime_guess |
| `native-tls` | `0.2.18` | `MIT OR Apache-2.0` | https://github.com/rust-native-tls/rust-native-tls |
| `open` | `5.4.5` | `MIT` | https://github.com/Byron/open-rs |
| `pdf-extract` | `0.12.1` | `MIT` | https://github.com/jrmuizel/pdf-extract |
| `pulldown-cmark` | `0.12.2` | `MIT` | https://github.com/raphlinus/pulldown-cmark |
| `quick-xml` | `0.37.5` | `MIT` | https://github.com/tafia/quick-xml |
| `rand` | `0.9.5` | `MIT OR Apache-2.0` | https://github.com/rust-random/rand |
| `regex` | `1.13.2` | `MIT OR Apache-2.0` | https://github.com/rust-lang/regex |
| `reqwest` | `0.13.5` | `MIT OR Apache-2.0` | https://github.com/seanmonstar/reqwest |
| `rusqlite` | `0.43.0` | `MIT` | https://github.com/rusqlite/rusqlite |
| `rust-embed` | `8.14.0` | `MIT` | https://pyrossh.dev/repos/rust-embed |
| `rust_xlsxwriter` | `0.104.0` | `MIT OR Apache-2.0` | https://github.com/jmcnamara/rust_xlsxwriter |
| `rustls` | `0.23.48` | `Apache-2.0 OR ISC OR MIT` | https://github.com/rustls/rustls |
| `rustls-native-certs` | `0.8.5` | `Apache-2.0 OR ISC OR MIT` | https://github.com/rustls/rustls-native-certs |
| `rustls-pki-types` | `1.16.0` | `MIT OR Apache-2.0` | https://github.com/rustls/pki-types |
| `serde` | `1.0.229` | `MIT OR Apache-2.0` | https://github.com/serde-rs/serde |
| `serde_json` | `1.0.154` | `MIT OR Apache-2.0` | https://github.com/serde-rs/json |
| `sha2` | `0.10.9` | `MIT OR Apache-2.0` | https://github.com/RustCrypto/hashes |
| `subtle` | `2.6.1` | `BSD-3-Clause` | https://github.com/dalek-cryptography/subtle |
| `tempfile` | `3.27.0` | `MIT OR Apache-2.0` | https://github.com/Stebalien/tempfile |
| `thiserror` | `2.0.21` | `MIT OR Apache-2.0` | https://github.com/dtolnay/thiserror |
| `tiff` | `0.11.3` | `MIT` | https://github.com/image-rs/image-tiff |
| `tokio` | `1.54.1` | `MIT` | https://github.com/tokio-rs/tokio |
| `tokio-native-tls` | `0.3.1` | `MIT` | https://github.com/tokio-rs/tls |
| `tokio-rustls` | `0.26.6` | `MIT OR Apache-2.0` | https://github.com/rustls/tokio-rustls |
| `tokio-tungstenite` | `0.28.0` | `MIT` | https://github.com/snapview/tokio-tungstenite |
| `tokio-util` | `0.7.20` | `MIT` | https://github.com/tokio-rs/tokio |
| `tower` | `0.5.3` | `MIT` | https://github.com/tower-rs/tower |
| `tower-http` | `0.6.11` | `MIT` | https://github.com/tower-rs/tower-http |
| `tracing` | `0.1.44` | `MIT` | https://github.com/tokio-rs/tracing |
| `tracing-subscriber` | `0.3.23` | `MIT` | https://github.com/tokio-rs/tracing |
| `ttf-parser` | `0.25.1` | `MIT OR Apache-2.0` | https://github.com/harfbuzz/ttf-parser |
| `unicode-normalization` | `0.1.26` | `(MIT OR Apache-2.0) AND Unicode-3.0` | https://github.com/unicode-rs/unicode-normalization |
| `url` | `2.5.9` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url |
| `uuid` | `1.29.3` | `Apache-2.0 OR MIT` | https://github.com/uuid-rs/uuid |
| `walkdir` | `2.5.1` | `Unlicense/MIT` | https://github.com/BurntSushi/walkdir |
| `wasm-bindgen` | `0.2.130` | `MIT OR Apache-2.0` | https://github.com/wasm-bindgen/wasm-bindgen |
| `wasm-bindgen-futures` | `0.4.80` | `MIT OR Apache-2.0` | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/futures |
| `web-sys` | `0.3.107` | `MIT OR Apache-2.0` | https://github.com/wasm-bindgen/wasm-bindgen/tree/master/crates/web-sys |
| `windows-sys` | `0.61.2` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs *(Windows tray)* |
| `zeroize` | `1.9.2` | `Apache-2.0 OR MIT` | https://github.com/RustCrypto/utils |
| `zip` | `2.6.1` | `MIT` | https://github.com/zip-rs/zip2 |

---

## 5. Transitive SPDX License Summary (All 611 Workspace Crates)

- **MIT / Apache-2.0 (dual or single):** `541` crates
- **Unicode-3.0 (standalone or combined with MIT/Apache-2.0):** `21` crates
- **BSD-2-Clause / BSD-3-Clause / 0BSD (standalone or combined):** `17` crates
- **Zlib (standalone or dual):** `14` crates
- **Unlicense / CC0-1.0 (standalone or dual):** `9` crates
- **ISC (standalone or combined, including `ring`):** `6` crates
- **MPL-2.0 (weak file-level copyleft, unmodified):** `3` crates (`cssparser`, `dtoa-short`, `option-ext`)
- **BSL-1.0 (standalone or dual):** `2` crates (`xxhash-rust`, `ryu`)
- **CDLA-Permissive-2.0:** `1` crate (`webpki-root-certs`)
- **Strong copyleft (`GPL`-only, `AGPL`, `LGPL`-only, `SSPL`):** **`0` crates**

To regenerate the live crate license inventory locally at any time, run:

```bash
cargo metadata --format-version 1
```
