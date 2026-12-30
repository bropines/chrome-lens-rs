# chrome-lens-rs

Google Lens OCR and translation from Rust, through the same `crupload` endpoint
Chromium's lens overlay uses. No Google account, no API key of your own, no
headless browser.

> Want raw speed, a single ~3 MB native binary, and ~3 MB of background RAM? You're in the right place. Prefer Python, overlay/manga rendering, or feeling like a "clever little sunshine"? Grab **[chrome-lens-py](https://github.com/bropines/chrome-lens-py)** instead 😉.

```rust
use chrome_lens_ocr::{LensClient, ScanOptions};

let client = LensClient::new(None);

// OCR.
let page = client.scan_path("screenshot.png", &ScanOptions::default()).await?;
println!("{}", page.full_text);

// OCR plus translation into Russian.
let page = client
    .scan_path("screenshot.png", &ScanOptions::default().translate_to("ru"))
    .await?;
for paragraph in &page.paragraphs {
    // Each line's share of the translation, where its source line was - which
    // is where Chromium draws it too.
    for line in &paragraph.lines {
        println!("{:?} -> {:?} at {:?}", line.text, line.translation, line.geometry);
    }
}
```

Each paragraph, line and word carries a `GeometryData` box so you can place
text back over the picture. The coordinates are always fractions of the image,
so multiply by whichever copy you are drawing on — a downscale preserves the
aspect ratio, and a fraction is invariant under that. (The server may send a
box in pixels instead; those are divided back down on the way out, so callers
have one rule rather than two.)

There is a CLI for looking at a response:

```
cargo run -- image.png --to ru
```

## Using your own HTTP client

`LensClient` is a convenience, not the interface. If you already have an HTTP
client with your own proxy settings, timeouts, cancellation and a test double,
use the four pieces directly and skip it:

```rust
use chrome_lens_ocr::{
    image_processor::{self, AlphaMode},
    parse_response_bytes, request_body, request_headers,
    DEFAULT_API_KEY, LENS_CRUPLOAD_ENDPOINT,
};

let image = image_processor::process_image_from_bytes(png, AlphaMode::Contrast)?;
let body = request_body(&image, &options)?;
let headers = request_headers(DEFAULT_API_KEY);   // (name, value) pairs

let reply = your_client.post(LENS_CRUPLOAD_ENDPOINT, headers, body)?;
let page = parse_response_bytes(&reply, image.width, image.height)?;
```

`objects_request` gives you the `LensOverlayServerRequest` itself if you want to
inspect or amend it before encoding.

Turn the client off and you do not link a second HTTP stack:

```toml
chrome_lens_ocr = { version = "0.6", default-features = false }
```

That takes the dependency tree from **358 crates to 50** — no reqwest, hyper or
tokio. The features are `client` (`LensClient`, on by default), `bin` (the two
binaries, implies `client`) and `extra-formats` (webp, gif and bmp decoders on
top of the mandatory jpeg and png).

Two things the crate deliberately leaves to you: `request_headers` returns no
transport headers, so `Accept-Encoding` and `Content-Length` are your client's
business — and `parse_response_bytes` wants the **decompressed** body, because
a client that advertised gzip and handed back the compressed bytes fails there
as a protobuf error, which is a confusing way to learn about a
`Content-Encoding`.

## Searching the web with an image

Visual matches, exact matches, an AI overview, products a tab away — what
Chrome's "Search with Google Lens" does. None of it is in Lens's response: it
is Google's results page, addressed by two ids that name an upload. So a search
is three requests and a URL:

```rust
use chrome_lens_ocr::{LensClient, ScanOptions, SearchRequest, Selection};

let client = LensClient::new(None);
let found = client
    .search_path("photo.jpg", &ScanOptions::default(), SearchRequest::new(Selection::WholeImage))
    .await?;
// Open it in the user's own browser.
println!("{}", found.url);

// AI Mode, with a question:
let request = SearchRequest::new(Selection::WholeImage).ask("what plant is this?");
```

`Selection::Region { region, crop }` searches one part, and
`Selection::Object(id)` one of the things Lens detected (`found.objects`), as
tapping a dot in Chrome does.

With your own HTTP client, `search` exposes the same steps without I/O:
`cluster_info_request_body` to [`LENS_CLUSTER_INFO_ENDPOINT`], then
`SearchSession::from_cluster_info`, `objects_request_body` and `interaction` —
each posted to `session.crupload_url()` — and the URL on the returned
`PendingSearch`, to open once the interaction has been answered. The module's
docs walk through it.

Two things the protocol imposes. The page must open in the **user's own**
browser: a headless browser, a fresh profile or an app's embedded web view gets
Google's "unusual traffic" check instead of results. And a session lives about
half an hour. There is no shopping mode: Google's shopping tab, asked for
directly, never sees the picture.

The URLs are byte for byte the ones chrome-lens-py builds — a test pins it — and
the flow was worked out and checked live by chrome-lens-userscript.

The CLI does it too: `cargo run -- photo.jpg --search [--ask "question"]`.

## Signing in to a Google account

Off by default. Desktop Chrome can sign Lens requests with the user's google.com
cookie session instead of sending them anonymously (its *Identity Delegation*
mode), and so can the client:

```rust
use chrome_lens_ocr::{GoogleIdentity, LensClient};

// A cookies.txt or JSON export of google.com cookies, or a Cookie header line.
// It must hold SAPISID (or __Secure-3PAPISID / __Secure-1PAPISID).
let identity = GoogleIdentity::from_file("google-cookies.txt")?;
let client = LensClient::new(None).with_identity(identity);
```

Requests then go to `lensfrontend-pa.clients6.google.com` with the cookies and
`Authorization: SAPISIDHASH <ts>_<sha1>_e`, a hash over the account's e-mail,
the time, `SAPISID` and the origin. Unless `with_email` gives it, the e-mail
is looked up with the same cookies: `accounts.google.com/ListAccounts` as
Chrome does (it needs accounts.google.com's own cookies), then the
`ogs.google.com` account widget, which works from google.com cookies alone. clients6
insists on `X-Goog-Encode-Response-If-Executable: base64` and answers in base64,
which `identity::decode_body` unwraps.

If Google refuses a signed request (401/403), it goes again anonymously, a
warning is logged and the client stays anonymous; `signed_in()` says which. A
search refused halfway starts over in an anonymous session, because its ids are
only good on the host that issued them; `ImageSearch::signed_in` reports how it
ran. The cookies are the whole account: they go to Google's own hosts only and
are kept out of logs and `Debug`.

With your own HTTP client, `identity` has the pieces: `GoogleIdentity::headers`,
`signed_url`, `decode_body`, `is_refusal`, `email_from_list_accounts` and
`SearchSession::on_signed_host`. The CLI takes `--google-cookies FILE` and
`--google-email`. This mirrors chrome-lens-py, and the hash is pinned to the
same test vector.

## Where this came from

A fork of [KolbyML/chrome-lens-ocr](https://github.com/KolbyML/chrome-lens-ocr),
which is itself a Rust reimplementation of a subset of
[chrome-lens-py](https://github.com/bropines/chrome-lens-py). This fork brings
it up to what chrome-lens-py 4.0.0 actually sends and reads.

### The protos are generated, not transcribed

The fork's `src/proto.rs` was about two hundred lines of prost structs with
field numbers typed in by hand. Those are now generated at build time from
Chromium's own `.proto` files, vendored under `third_party/lens_server_proto`
and pinned to one commit in `CHROMIUM_COMMIT` beside them.

Re-pin them with:

```
cargo run --bin update-protos -- --ref main
```

which resolves the ref to a commit, downloads the directory, checks that every
import of every file resolves, drops files upstream has removed, and exits
non-zero on any problem. Two files are excluded, each with its reason printed on
every run: `aim_communication.proto` and `search_communication.proto` both
import protos from `third_party/omnibox_proto` (and the first from
`components/optimization_guide` too), which do not live in this directory, and
nothing here uses either.

prost cannot read protobuf editions at all — it maps `syntax` onto a two-value
enum and panics on anything else ([tokio-rs/prost#1031], open) — and most of
these files are editions. So `build.rs` has protoc produce a descriptor set and
rewrites each editions file's `syntax` to the pre-editions one with the same
field-presence semantics: `proto3` for the files that declare
`features.field_presence = IMPLICIT`, `proto2` for the rest. That distinction
matters on the wire — see `build.rs`, which spells out why, and the two
per-field overrides neither syntax can express.

protoc comes from `protoc-bin-vendored` rather than the host, so there is
nothing to install and the version is pinned: an older protoc *skips* an
editions file rather than failing, which is a silent way to ship stale code.

### What the request was missing

Measured against `create_ocr_translate_request` in chrome-lens-py. The fork did
not send:

- **`client_filters`.** Chromium always sends exactly one filter: `AUTO_FILTER`,
  or `TRANSLATE` which *replaces* it and carries the target language. The fork
  sent none — a state real Chrome never produces. It also meant translation was
  unreachable: the fork read `deep_gleams[].translation`, but Lens only fills
  that in when asked through the `TRANSLATE` filter, so `LensResult.translation`
  could never be anything but `None`.
- `request_id.time_usec`
- `rendering_context.rendering_environment = RENDERING_ENV_LENS_OVERLAY`, which
  is what Chromium pairs with `SURFACE_CHROMIUM`/`PLATFORM_WEB`.

An unset OCR language is now the empty string rather than `"en"`, because those
are different requests and the empty one is what Chromium sends by default.

### What the image handling was missing

| | before | now |
|---|---|---|
| when to downscale | either side over 1500 px | area over 1.5 MP **and** a side over 1600 px, which is `lens::ShouldDownscaleSize` |
| upload format | always re-encoded PNG | JPEG at quality 40, `kLensOverlayImageCompressionQuality` |
| transparency | flattened by the PNG encoder | kept, then flattened onto white or black by content luminance |

The resize rule matters in both directions: a 1600x900 screenshot is under the
area limit, so Chromium sends it untouched where the old rule shrank it and lost
OCR detail. And PNG of a screenshot is several times the size of the equivalent
JPEG, so the old encoding paid for every upload and got nothing back.

The transparency choice is measured, not guessed: the server composites a
transparent upload onto black, so black text on a transparent PNG reads back
empty if the alpha survives, and white text vanishes if it is flattened onto
white. Picking the background by luminance reads both. Pass
`AlphaMode::Flatten` for the plain white behaviour.

## Not implemented

- Region OCR — OCR of a selection rather than the whole image
  (`create_region_request` in chrome-lens-py).
- Session continuity. `sequence_id`/`image_sequence_id` are 1 with a fresh uuid
  per request; there is no follow-up interaction on the same image, and no
  cookies.
- Retries and rate limiting. chrome-lens-py holds a semaphore and retries on
  429/5xx; a tight capture loop here will not.

## Related

- [chrome-lens-py](https://github.com/bropines/chrome-lens-py) — the Python
  library and `lens_scan` CLI, with a warm daemon, ShareX integration and the
  text renderer. The reference for what goes on the wire.
- [chrome-lens-ocr](https://github.com/dimdenGD/chrome-lens-ocr) — dimdenGD's
  JavaScript original, where the endpoint was first worked out.

## Licence

MIT, as the upstream fork is. Upstream's copyright notice is kept in
[LICENSE](LICENSE) alongside this fork's.

## Disclaimer

This uses an undocumented Google endpoint and is not affiliated with or endorsed
by Google. It can break without notice, Google's terms of service apply to how
you use it, and images you scan are uploaded to Google's servers.

[tokio-rs/prost#1031]: https://github.com/tokio-rs/prost/issues/1031


## Standalone CLI, Daemon & Installers

`chrome_lens_ocr` ships as a **single native binary** (no Python, no `uv`/venv, no OpenSSL DLLs), compatible with `chrome-lens-py`'s `~/.config/chrome-lens-py/config.json`, `service.json`, and ShareX custom uploader (`/v1/ocr/raw`).

### Install

- **Windows (PowerShell):**
  ```powershell
  irm https://raw.githubusercontent.com/bropines/chrome-lens-rs/master/scripts/install.ps1 | iex
  # Or from a local build:
  .\scripts\install.ps1 -LocalExe .\dist\chrome_lens_ocr.exe -InstallService -SetupShareX
  ```
- **Windows (Scoop):** `bucket/chrome-lens-ocr.json`
- **macOS / Linux (Homebrew):**
  ```sh
  brew install bropines/tap/chrome-lens-ocr
  ```
- **macOS / Linux (shell):**
  ```sh
  curl -fsSL https://raw.githubusercontent.com/bropines/chrome-lens-rs/master/scripts/install.sh | sh
  ```

### Commands

```text
chrome_lens_ocr <image...> [options]
chrome_lens_ocr serve [--service | --auto] [--host H] [--port P] [--token T] [--allow-origin O]
chrome_lens_ocr daemon [status | stop]
chrome_lens_ocr service [install | uninstall | status]
chrome_lens_ocr sharex [--mode uploader|sxcu] [--port P]
chrome_lens_ocr config [show | path]
chrome_lens_ocr status
chrome_lens_ocr version
```

Common flags:
- `--lang <code>` — OCR language (omitted = not stated, like Chromium)
- `-t, --to, --translate <code>` — target translation language
- `--from, --translate-from <code>` — source language
- `--proxy <url>` — HTTP/HTTPS/SOCKS proxy (overrides `config.json` / `LENS_PROXY`)
- `--format text|json|jsonl|oneline|hocr|tsv` (`--oneline`, `-b`, `-ol`, `--get-coords`)
- `-sx, --sharex` — copy recognized/translated text to clipboard (Win32 native / `pbcopy` / `wl-copy` / `xclip`)
- `--concurrency <1..30>` — parallel batch OCR across multiple images
- `-q, --quiet` — suppress metadata lines on stderr

### Local HTTP Daemon (ShareX-compatible)

Endpoints:
- `GET /health`, `GET /` — liveness (no token required)
- `GET /v1/version` — version & capabilities
- `POST /v1/ocr/raw` — raw image bytes (`image/png|jpeg|webp|bmp`), query params `translate_to`, `translate_from`, `ocr_language`, `format=text|json`
- `POST /v1/ocr` — JSON (`image_b64` or loopback-only `image` path)
- `GET /v1/status`, `POST /v1/shutdown` — managed mode (`--service` / `--auto`), Bearer token required

Security defaults: `X-Request-ID` echoed on every response, constant-time Bearer token check, strict `Origin` allowlist (empty by default), `32 MiB` body cap, `Transfer-Encoding` rejected.

### Footprint vs `chrome-lens-py`

Measured on Windows 11 (x64):

| Metric | `chrome-lens-py` v4.1.0 | `chrome-lens-rs` v0.6.0 |
|---|---|---|
| Artifact | Python + `uv` + venv + `pythonw.exe` | 1 `.exe` (~6.6 MB) |
| Background processes | 2 (`supervisor` + `daemon`) | 1 |
| Private RAM | 42.8 MB | 3.0 MB |
| Working Set RAM | 67.9 MB | 17.5 MB |
| Cold start | ~5 s | < 0.5 s |

## Related projects

- **[chrome-lens-py](https://github.com/bropines/chrome-lens-py)** — Python library, CLI, HTTP daemon, and overlay/manga renderer (grab it if you prefer Python or need in-image translation rendering).
- **[chrome-lens-userscript](https://github.com/bropines/chrome-lens-userscript)** — self-contained Tampermonkey userscript for in-place image translation (no server).
- **[seenly](https://github.com/bropines/seenly)** — Kotlin Multiplatform in-place image, screenshot, manga, and screen translator (Lens protocol).
- **[seenly-desktop](https://github.com/bropines/seenly-desktop)** — in-place Google Lens screen translator overlay for Windows games (Rust + `chrome-lens-rs`).
- **[glossa](https://github.com/bropines/glossa)** — fast, small desktop translator in Rust (Windows, macOS, Linux) with Google Lens OCR, dictionaries, and AI translators.
- **[google-screen-ai-wraper](https://github.com/bropines/google-screen-ai-wraper)** — Python wrapper and CLI for Google's local ScreenAI OCR.
- **[oneocr-onnx-python](https://github.com/bropines/oneocr-onnx-python)** — pure Python + ONNX Runtime implementation of Windows 11 Snipping Tool OCR.
- **[homebrew-tap](https://github.com/bropines/homebrew-tap)** — Homebrew tap for `lens-scan` and `chrome-lens-ocr`.
