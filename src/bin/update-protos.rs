//! Re-pin the vendored Lens protos to a Chromium commit.
//!
//!     cargo run --bin update-protos -- [--ref main]
//!
//! What it does, in order:
//!
//! 1. Resolves the ref to one commit, so every file comes from the same tree.
//! 2. Lists and downloads `third_party/lens_server_proto/*.proto` from it.
//! 3. Checks that every import of every file being compiled resolves to a file
//!    that is also being compiled (or to a well-known `google/protobuf` proto).
//! 4. Writes them into `third_party/lens_server_proto/`, drops files that no
//!    longer exist upstream, and records the commit in `CHROMIUM_COMMIT`.
//!
//! It exits non-zero on ANY problem. Nothing is skipped quietly: a missing
//! file or an import that cannot be resolved is a failure, because the
//! alternative is a half-updated tree that builds and then disagrees with the
//! live endpoint about field numbers.
//!
//! This mirrors `scripts/update_protos.py` in chrome-lens-py, which generates
//! the Python side from the same directory. The two should be re-pinned
//! together; `CHROMIUM_COMMIT` is what says whether they agree.
//!
//! Transient failures are not problems in that sense: a connection error, a
//! 5xx, or GitHub's rate limiting (429, or 403 with the rate-limit headers) is
//! retried a few times with exponential backoff, honouring `Retry-After`, and
//! only then reported. Anything else (a 404 included) fails at once.
//!
//! Set `GITHUB_TOKEN` to avoid the unauthenticated rate limits; it is sent to
//! api.github.com and raw.githubusercontent.com and nowhere else.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};

const CHROMIUM: &str = "chromium/chromium";
const PROTO_DIR: &str = "third_party/lens_server_proto";

/// Files deliberately not vendored. Each entry carries a reason that is
/// printed on every run, so an exclusion can never go unnoticed.
const EXCLUDED: &[(&str, &str)] = &[
    (
        "aim_communication.proto",
        "imports tool_mode.proto, model_mode.proto (third_party/omnibox_proto) and \
         actions_data.proto -> common_quality_data.proto (components/optimization_guide), \
         none of which live in this directory; vendoring it would mean vendoring \
         unrelated Chromium protos under their full import paths. The client never uses it.",
    ),
    (
        "search_communication.proto",
        "imports input_type.proto (third_party/omnibox_proto, package omnibox) since \
         chromium@d717a509 - the same directory aim_communication.proto reaches into, \
         and excluded for the same reason. Nothing imports it and the client never uses it.",
    ),
];

/// Imports that protoc resolves from its own bundled include directory.
const WELL_KNOWN_PREFIX: &str = "google/protobuf/";

fn vendor_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(PROTO_DIR)
}

/// Attempts per request, the first one included.
const ATTEMPTS: u32 = 4;

/// Wait before the first retry when the server does not say; it doubles on
/// each further retry (2 s, 4 s, 8 s).
const FIRST_BACKOFF: Duration = Duration::from_secs(2);

/// The longest server-requested wait worth sitting out. GitHub's primary API
/// limit resets hourly; a weekly check is better off failing than idling.
const MAX_WAIT: Duration = Duration::from_secs(60);

/// Hosts that may see `GITHUB_TOKEN`.
const TOKEN_HOSTS: &[&str] = &[
    "https://api.github.com/",
    "https://raw.githubusercontent.com/",
];

/// Why one attempt did not produce a body.
enum Failure {
    /// Worth another attempt, after the server's wait if it named one.
    Transient {
        error: anyhow::Error,
        wait: Option<Duration>,
    },
    /// Retrying cannot help.
    Fatal(anyhow::Error),
}

fn backoff(retry: u32) -> Duration {
    FIRST_BACKOFF * 2u32.saturating_pow(retry.saturating_sub(1))
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// Whether GitHub says the rate limit for this token (or address) is spent.
fn rate_limit_spent(headers: &HeaderMap) -> bool {
    header_u64(headers, "x-ratelimit-remaining") == Some(0)
}

/// How long the server asked us to wait: `Retry-After` in seconds (the
/// HTTP-date form is not used by GitHub and falls back to backoff), else the
/// time until `x-ratelimit-reset` when the limit is spent.
fn server_wait(headers: &HeaderMap, now: u64) -> Option<Duration> {
    if let Some(secs) = header_u64(headers, RETRY_AFTER.as_str()) {
        return Some(Duration::from_secs(secs));
    }
    if rate_limit_spent(headers) {
        let reset = header_u64(headers, "x-ratelimit-reset")?;
        return Some(Duration::from_secs(reset.saturating_sub(now)));
    }
    None
}

/// 429 and 5xx are transient. So is a 403 that is GitHub rate limiting
/// rather than a refusal: it carries `Retry-After` (secondary limit) or a
/// spent `x-ratelimit-remaining` (primary limit).
fn is_transient(status: StatusCode, headers: &HeaderMap) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
        || (status == StatusCode::FORBIDDEN
            && (headers.contains_key(RETRY_AFTER) || rate_limit_spent(headers)))
}

async fn get_once(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, Failure> {
    let mut request = client
        .get(url)
        .header(reqwest::header::USER_AGENT, "chrome-lens-rs-update-protos");
    if let Ok(token) = std::env::var("GITHUB_TOKEN")
        && !token.is_empty()
        && TOKEN_HOSTS.iter().any(|host| url.starts_with(host))
    {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.map_err(|e| {
        let fatal = e.is_builder();
        let error = anyhow::Error::new(e).context(format!("GET {url} failed"));
        if fatal {
            Failure::Fatal(error)
        } else {
            Failure::Transient { error, wait: None }
        }
    })?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.bytes().await.map_err(|e| Failure::Transient {
        error: anyhow::Error::new(e).context(format!("GET {url}: reading the body failed")),
        wait: None,
    })?;
    if status.is_success() {
        return Ok(body.to_vec());
    }
    let error = anyhow!(
        "GET {url} returned {status}: {}",
        String::from_utf8_lossy(&body)
            .chars()
            .take(300)
            .collect::<String>()
    );
    if is_transient(status, &headers) {
        Err(Failure::Transient {
            error,
            wait: server_wait(&headers, now_epoch()),
        })
    } else {
        Err(Failure::Fatal(error))
    }
}

/// GET `url`, retrying transient failures (see the module docs).
async fn get(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let mut attempt = 1;
    loop {
        let (error, wait) = match get_once(client, url).await {
            Ok(body) => return Ok(body),
            Err(Failure::Fatal(error)) => return Err(error),
            Err(Failure::Transient { error, wait }) => (error, wait),
        };
        if attempt >= ATTEMPTS {
            return Err(error.context(format!("giving up after {ATTEMPTS} attempts")));
        }
        let wait = match wait {
            Some(wait) if wait > MAX_WAIT => {
                return Err(error.context(format!(
                    "the server asked to wait {}s, longer than the {}s worth waiting",
                    wait.as_secs(),
                    MAX_WAIT.as_secs()
                )));
            }
            Some(wait) => wait,
            None => backoff(attempt),
        };
        eprintln!(
            "{error:#}\n  transient; retrying in {}s (attempt {}/{ATTEMPTS})",
            wait.as_secs(),
            attempt + 1
        );
        tokio::time::sleep(wait).await;
        attempt += 1;
    }
}

async fn resolve_commit(client: &reqwest::Client, git_ref: &str) -> Result<String> {
    let url = format!("https://api.github.com/repos/{CHROMIUM}/commits/{git_ref}");
    let body = get(client, &url).await?;
    let value: serde_json::Value = serde_json::from_slice(&body)?;
    value["sha"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("no commit sha in the response for {git_ref}"))
}

async fn list_protos(client: &reqwest::Client, commit: &str) -> Result<Vec<String>> {
    let url = format!("https://api.github.com/repos/{CHROMIUM}/contents/{PROTO_DIR}?ref={commit}");
    let body = get(client, &url).await?;
    let entries: serde_json::Value = serde_json::from_slice(&body)?;
    let entries = entries
        .as_array()
        .ok_or_else(|| anyhow!("{PROTO_DIR} at {commit} did not list as a directory"))?;

    let mut names: Vec<String> = entries
        .iter()
        .filter(|e| e["type"] == "file")
        .filter_map(|e| e["name"].as_str())
        .filter(|name| name.ends_with(".proto"))
        .map(str::to_owned)
        .collect();
    names.sort();

    if names.is_empty() {
        bail!("no .proto files listed under {PROTO_DIR} at {commit}");
    }
    Ok(names)
}

/// Every `import "x";` in a proto file, in source order.
fn imports_of(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in source.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("import") else {
            continue;
        };
        // `import public "x";` and `import weak "x";` are both imports.
        let rest = rest.trim_start();
        let rest = rest
            .strip_prefix("public")
            .or_else(|| rest.strip_prefix("weak"))
            .unwrap_or(rest)
            .trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            continue;
        };
        if let Some(end) = rest.find('"') {
            found.push(rest[..end].to_owned());
        }
    }
    found
}

fn check_imports(sources: &[(String, String)]) -> Result<()> {
    let available: BTreeSet<&str> = sources.iter().map(|(name, _)| name.as_str()).collect();
    let mut problems = Vec::new();
    for (name, source) in sources {
        for imported in imports_of(source) {
            if imported.starts_with(WELL_KNOWN_PREFIX) || available.contains(imported.as_str()) {
                continue;
            }
            problems.push(format!(
                "{name} imports {imported:?}, which is not being vendored"
            ));
        }
    }
    if !problems.is_empty() {
        bail!(
            "unresolvable imports (vendor the missing file's source too, or exclude \
             the importer - with a reason - in EXCLUDED):\n  {}",
            problems.join("\n  ")
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut git_ref = "main".to_owned();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--ref" => {
                git_ref = args
                    .next()
                    .ok_or_else(|| anyhow!("--ref needs a branch, tag or commit"))?;
            }
            "-h" | "--help" => {
                println!("usage: cargo run --bin update-protos -- [--ref <branch|tag|commit>]");
                return Ok(());
            }
            other => bail!("unexpected argument {other:?} (try --help)"),
        }
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()?;

    let commit = resolve_commit(&client, &git_ref).await?;
    println!("Chromium {git_ref} = {commit}");

    let listed = list_protos(&client, &commit).await?;
    let excluded: BTreeSet<&str> = EXCLUDED.iter().map(|(name, _)| *name).collect();
    for (name, reason) in EXCLUDED {
        if listed.iter().any(|n| n == name) {
            println!("EXCLUDED {name}: {reason}");
        } else {
            println!("NOTE {name} is in EXCLUDED but upstream no longer has it; drop the entry.");
        }
    }
    let wanted: Vec<String> = listed
        .into_iter()
        .filter(|name| !excluded.contains(name.as_str()))
        .collect();

    let base = format!("https://raw.githubusercontent.com/{CHROMIUM}/{commit}/{PROTO_DIR}");
    let mut sources = Vec::with_capacity(wanted.len());
    for name in &wanted {
        let body = get(&client, &format!("{base}/{name}")).await?;
        let text = String::from_utf8(body).with_context(|| format!("{name} is not valid UTF-8"))?;
        sources.push((name.clone(), text));
    }
    println!("Downloaded {} proto file(s).", sources.len());

    check_imports(&sources)?;

    let dir = vendor_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;

    // Drop files upstream no longer has, so a renamed proto cannot linger and
    // keep compiling against a message that is gone.
    let keep: BTreeSet<&str> = sources.iter().map(|(name, _)| name.as_str()).collect();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        let is_stale = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.ends_with(".proto") && !keep.contains(name));
        if is_stale {
            println!("  removing stale {}", path.display());
            std::fs::remove_file(&path)?;
        }
    }

    for (name, text) in &sources {
        std::fs::write(dir.join(name), text.as_bytes())
            .with_context(|| format!("writing {name}"))?;
    }
    std::fs::write(dir.join("CHROMIUM_COMMIT"), format!("{commit}\n"))?;

    println!(
        "Vendored {} proto file(s) from chromium@{}.",
        sources.len(),
        &commit[..12]
    );
    println!("Now run `cargo build` - build.rs compiles these with a pinned protoc.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn transient_statuses() {
        let none = HeaderMap::new();
        assert!(is_transient(StatusCode::TOO_MANY_REQUESTS, &none));
        assert!(is_transient(StatusCode::INTERNAL_SERVER_ERROR, &none));
        assert!(is_transient(StatusCode::BAD_GATEWAY, &none));
        assert!(is_transient(StatusCode::SERVICE_UNAVAILABLE, &none));
        assert!(!is_transient(StatusCode::NOT_FOUND, &none));
        assert!(!is_transient(StatusCode::UNAUTHORIZED, &none));
        // A plain 403 is a refusal; with rate-limit headers it is throttling.
        assert!(!is_transient(StatusCode::FORBIDDEN, &none));
        assert!(is_transient(
            StatusCode::FORBIDDEN,
            &headers(&[("retry-after", "30")])
        ));
        assert!(is_transient(
            StatusCode::FORBIDDEN,
            &headers(&[("x-ratelimit-remaining", "0")])
        ));
        assert!(!is_transient(
            StatusCode::FORBIDDEN,
            &headers(&[("x-ratelimit-remaining", "12")])
        ));
    }

    #[test]
    fn server_wait_prefers_retry_after() {
        let h = headers(&[
            ("retry-after", "7"),
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "2000"),
        ]);
        assert_eq!(server_wait(&h, 1000), Some(Duration::from_secs(7)));
    }

    #[test]
    fn server_wait_from_rate_limit_reset() {
        let h = headers(&[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", "1045"),
        ]);
        assert_eq!(server_wait(&h, 1000), Some(Duration::from_secs(45)));
        // A reset already in the past means retry now, not underflow.
        assert_eq!(server_wait(&h, 2000), Some(Duration::ZERO));
        // Remaining quota: the reset time says nothing about waiting.
        let h = headers(&[
            ("x-ratelimit-remaining", "5"),
            ("x-ratelimit-reset", "1045"),
        ]);
        assert_eq!(server_wait(&h, 1000), None);
    }

    #[test]
    fn server_wait_ignores_http_date() {
        let h = headers(&[("retry-after", "Wed, 21 Oct 2026 07:28:00 GMT")]);
        assert_eq!(server_wait(&h, 0), None);
    }

    #[test]
    fn backoff_doubles() {
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(3), Duration::from_secs(8));
    }

    #[test]
    fn imports_are_found() {
        let source = "syntax = \"proto3\";\nimport \"a.proto\";\nimport public \"b.proto\";\n\
                      import weak \"c.proto\";\n// import \"d.proto\";\n";
        assert_eq!(imports_of(source), ["a.proto", "b.proto", "c.proto"]);
    }
}
