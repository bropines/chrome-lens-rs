# chrome-lens-rs

[![Release](https://img.shields.io/github/v/release/bropines/chrome-lens-rs?color=f74c00)](https://github.com/bropines/chrome-lens-rs/releases)
[![CI](https://github.com/bropines/chrome-lens-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/bropines/chrome-lens-rs/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.90%2B-orange.svg)](Cargo.toml)

> Fast, single-binary Google Lens OCR, translation, and ShareX-compatible HTTP daemon in Rust. Uses the Chromium `crupload` protobuf endpoint — no Google account, no API key, no headless browser.

Prefer Python, full manga/RTL rendering, or feeling like a "clever little sunshine"? Use **[chrome-lens-py](https://github.com/bropines/chrome-lens-py)** instead 😉.

## Why Rust

Measured on Windows 11 (x64):

| Metric | `chrome-lens-py` v4.1.0 | `chrome-lens-rs` v0.7.0 |
|---|---|---|
| Artifact | Python + `uv` + venv + `pythonw.exe` | 1 `.exe` (`3.37 MB`) |
| Background processes | 2 (`supervisor` + `daemon`) | 1 |
| Private RAM | `42.8 MB` | `2.8 MB` |
| Working Set RAM | `67.9 MB` | `11.6 MB` |
| Cold start | `~5 s` | `< 0.5 s` |

```mermaid
xychart-beta
    title "Idle RAM on Windows 11 (MB, lower is better)"
    x-axis ["Private RAM", "Working Set RAM"]
    y-axis "MB" 0 --> 75
    bar [42.8, 67.9]
    bar [2.8, 11.6]
```

> Legend: 1st bar = `chrome-lens-py v4.1.0` · 2nd bar = `chrome-lens-rs v0.7.0`

## Architecture

```mermaid
flowchart LR
    A["ShareX / CLI / Scripts"] -->|"POST /v1/ocr/raw"| B["chrome_lens_ocr (HTTP/1.1)"]
    B --> C["image_processor (JPEG q=40)"]
    C --> D["prost protobuf request"]
    D -->|"HTTP/2 + rustls"| E["Google Lens crupload"]
    E --> D
    D --> F["text / json / jsonl / hocr / tsv / clipboard"]
```

## Install

| Platform | Command |
|---|---|
| **Windows (PowerShell)** | `irm https://raw.githubusercontent.com/bropines/chrome-lens-rs/master/scripts/install.ps1 \| iex` |
| **Windows (Scoop)** | Manifest in `bucket/chrome-lens-ocr.json` |
| **macOS / Linux (Homebrew)** | `brew install bropines/tap/chrome-lens-ocr` |
| **macOS / Linux (Shell)** | `curl -fsSL https://raw.githubusercontent.com/bropines/chrome-lens-rs/master/scripts/install.sh \| sh` |
| **Rust library (slim, no HTTP stack)** | `chrome_lens_ocr = { version = "0.7", default-features = false }` |

## Quick Start

```sh
chrome_lens_ocr shot.png                     # OCR (auto language)
chrome_lens_ocr shot.png --to ru -sx         # Translate to Russian + copy to clipboard
chrome_lens_ocr *.png --format jsonl         # Batch OCR with concurrency
chrome_lens_ocr photo.jpg --search           # Google Lens visual search URL
chrome_lens_ocr service install              # Start HTTP daemon at login
chrome_lens_ocr sharex --mode uploader       # Patch ShareX UploadersConfig.json
chrome_lens_ocr status                       # Check config, service, and daemon
```

## CLI Reference

| Command | Purpose |
|---|---|
| `chrome_lens_ocr <image...> [opts]` | OCR, translate, or `--search` |
| `chrome_lens_ocr serve [--service \| --auto]` | Run local HTTP daemon (`127.0.0.1:8765`) |
| `chrome_lens_ocr daemon [status \| start \| stop \| restart]` | Control managed daemon |
| `chrome_lens_ocr service [install \| uninstall \| status]` | Manage login autostart |
| `chrome_lens_ocr sharex [--mode uploader \| sxcu]` | Configure ShareX uploader |
| `chrome_lens_ocr config [show \| path]` | Inspect merged settings |
| `chrome_lens_ocr status` / `version` | Diagnostics / version |

Key options: `--lang`, `-t/--to`, `--from`, `--proxy`, `--api-key`, `--format text|json|jsonl|oneline|hocr|tsv`, `--oneline`, `-b`, `-ol`, `--get-coords`, `-sx/--sharex`, `-q/--quiet`, `--concurrency 1..30`, `--flatten`, `--google-cookies`.

## Configuration

Compatible with `chrome-lens-py`:
- File: `~/.config/chrome-lens-py/config.json` (or `$XDG_CONFIG_HOME/chrome-lens-py/config.json`).
- Precedence: `CLI > config.json > LENS_* env > defaults`.
- Keys: `proxy`, `trust_env` (alias `no_env_proxy`), `api_key` (never saved), `endpoints`, `ocr_language`, `target_lang`, `source_lang`, `concurrency`, `port`, `daemon_idle_timeout`.

## HTTP API

| Method | Route | Auth | Notes |
|---|---|---|---|
| `GET` | `/health`, `/` | None | `{"status":"ok","version":"..."}` |
| `GET` | `/v1/version` | Optional | Version and capabilities |
| `POST` | `/v1/ocr/raw` | Token if set | Raw `image/*` bytes; `?format=text\|json&translate_to=` |
| `POST` | `/v1/ocr` | Token if set | JSON (`image_b64` or loopback `image` path) |
| `POST` | `/v1/region` | Token if set | JSON + normalized `region` crop re-OCR |
| `GET` | `/v1/status` | Bearer token | Managed mode only (`--service` / `--auto`) |
| `POST` | `/v1/shutdown` | Bearer token | Graceful stop (managed mode only) |

Defaults: `X-Request-ID` echoed on every response, constant-time Bearer auth, empty CORS `Origin` allowlist, `32 MiB` body limit, `Transfer-Encoding` rejected.

## Rust Library

```rust
use chrome_lens_ocr::{LensClient, ScanOptions};

let client = LensClient::new(None);
let page = client
    .scan_path("screenshot.png", &ScanOptions::default().translate_to("ru"))
    .await?;
println!("{}", page.full_text);
```

Feature flags:
- `client` (default): `LensClient` via `reqwest` (`rustls-tls`, `http2`, `socks`).
- `bin` (default): CLI, daemon, service, ShareX, `update-protos`.
- `extra-formats` (default): `webp`, `gif`, `bmp` decoders alongside `jpeg` and `png`.
- `default-features = false`: pure request/response protobuf helpers (no `reqwest`/`tokio`).

## Development

```sh
cargo test
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo build --release --bin chrome_lens_ocr
```

## Related Projects

- **[chrome-lens-py](https://github.com/bropines/chrome-lens-py)** — Python CLI, daemon, library, and overlay/manga renderer.
- **[chrome-lens-userscript](https://github.com/bropines/chrome-lens-userscript)** — self-contained Tampermonkey userscript for in-place image translation.
- **[seenly](https://github.com/bropines/seenly)** — Kotlin Multiplatform in-place image/manga/screen translator (Lens protocol).
- **[seenly-desktop](https://github.com/bropines/seenly-desktop)** — Windows game overlay translator (Rust + `chrome-lens-rs`).
- **[glossa](https://github.com/bropines/glossa)** — small desktop translator in Rust (Windows, macOS, Linux).
- **[google-screen-ai-wraper](https://github.com/bropines/google-screen-ai-wraper)** — Python wrapper and CLI for Google ScreenAI OCR.
- **[oneocr-onnx-python](https://github.com/bropines/oneocr-onnx-python)** — Python + ONNX Runtime Windows 11 Snipping Tool OCR.
- **[homebrew-tap](https://github.com/bropines/homebrew-tap)** — Homebrew tap for `lens-scan` and `chrome-lens-ocr`.

## License

MIT. Intended for educational and experimental use; comply with Google's Terms of Service.
