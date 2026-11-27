//! Signed-in Lens requests, the way desktop Chrome sends them.
//!
//! Chrome's Identity Delegation mode (`kLensComposeboxIdentityDelegation`)
//! signs a Lens request with the user's google.com cookie session instead of an
//! OAuth token. Against an anonymous request:
//!
//! - the host is `lensfrontend-pa.clients6.google.com` rather than
//!   `lensfrontend-pa.googleapis.com` - same paths, same API key;
//! - the request carries `Cookie`, `Origin: https://www.google.com`,
//!   `X-Goog-AuthUser`, `X-Goog-Encode-Response-If-Executable: base64` and
//!   `Authorization: SAPISIDHASH <ts>_<sha1>_e`. clients6 refuses a request
//!   without the encode header ("400 Request unsafe for trusted domain"), and
//!   with it the reply is base64 text: [`decode_body`] before parsing;
//! - the hash is SHA-1 of `"<email> <ts> <SAPISID> <origin>"`, which binds the
//!   account's e-mail in, unlike the web's `"<ts> <SAPISID> <origin>"`. The
//!   trailing `_e` marks that variant.
//!
//! When Google refuses a signed request (401/403), Chrome retries it
//! anonymously, and so does [`crate::LensClient`]. A search session cannot do
//! that halfway: its ids were issued by the host that answered `gsessionid`,
//! so it starts over instead. See [`IdentityRejected`].
//!
//! This module does no I/O except [`GoogleIdentity::from_file`]. It mirrors
//! chrome-lens-py's `core/identity.py`; the hash is pinned to a known vector.
//!
//! The cookies are credentials for the whole Google account. Nothing here logs
//! them, and [`GoogleIdentity`]'s `Debug` leaves them and the e-mail out.

use std::fmt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

/// The origin Chrome signs for.
pub const ORIGIN: &str = "https://www.google.com";
/// Lens's host for anonymous requests.
pub const ANONYMOUS_HOST: &str = "lensfrontend-pa.googleapis.com";
/// Lens's host for signed requests.
pub const SIGNED_HOST: &str = "lensfrontend-pa.clients6.google.com";
/// `crupload` on the signed host.
pub const LENS_SIGNED_CRUPLOAD_ENDPOINT: &str =
    "https://lensfrontend-pa.clients6.google.com/v1/crupload";
/// `gsessionid` on the signed host.
pub const LENS_SIGNED_CLUSTER_INFO_ENDPOINT: &str =
    "https://lensfrontend-pa.clients6.google.com/v1/gsessionid";
/// Where Chrome learns which accounts a cookie jar belongs to. GET it with the
/// jar's `Cookie` header and read the reply with [`email_from_list_accounts`].
pub const LIST_ACCOUNTS_URL: &str =
    "https://accounts.google.com/ListAccounts?gpsia=1&source=ChromiumBrowser&json=standard";

/// The account widget of Google's pages. [`LIST_ACCOUNTS_URL`] needs
/// accounts.google.com's own cookies and answers a google.com-only jar with no
/// address; this names the account from google.com cookies alone (measured
/// live by lens-kmp). GET it with the jar's `Cookie` and [`ORIGIN`], and read
/// the page with [`email_from_page`].
pub const ACCOUNT_WIDGET_URL: &str = "https://ogs.google.com/u/0/widget/account?hl=en";

/// Whether a status from a signed request means Google refused the signature.
#[must_use]
pub fn is_refusal(status: u16) -> bool {
    status == 401 || status == 403
}

/// Google refused a signed-in session partway through.
///
/// The first request of a session falls back to an anonymous one by itself. A
/// later one cannot - the session's ids belong to the signed host - so the
/// caller has to start over, and the new session runs anonymously.
/// `LensClient::search_image` does that itself; this surfaces only from the
/// lower-level pieces. Find it with `error.downcast_ref::<IdentityRejected>()`.
#[derive(Debug)]
pub struct IdentityRejected {
    /// What happened: an HTTP status, or why signing became unavailable.
    pub reason: String,
}

impl fmt::Display for IdentityRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the signed-in session cannot go on ({}); start a new one",
            self.reason
        )
    }
}

impl std::error::Error for IdentityRejected {}

/// The `Authorization` value for one signed request. `now` is Unix seconds.
#[must_use]
pub fn sapisid_hash(email: &str, sapisid: &str, origin: &str, now: u64) -> String {
    let digest = sha1_smol::Sha1::from(format!("{email} {now} {sapisid} {origin}"))
        .digest()
        .to_string();
    format!("SAPISIDHASH {now}_{digest}_e")
}

/// The cookie the hash is over, in order of preference. A jar from an embedded
/// browser's sign-in can lack the plain one; Google sets the partitioned twins
/// to the same value.
pub const SAPISID_NAMES: [&str; 3] = ["SAPISID", "__Secure-3PAPISID", "__Secure-1PAPISID"];

fn sapisid_of(jar: &[(String, String)]) -> Option<&str> {
    SAPISID_NAMES.iter().find_map(|name| {
        jar.iter()
            .find(|(n, v)| n == name && !v.is_empty())
            .map(|(_, v)| v.as_str())
    })
}

fn google_domain(domain: &str) -> bool {
    let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    domain == "google.com" || domain.ends_with(".google.com")
}

fn insert(jar: &mut Vec<(String, String)>, name: &str, value: &str) {
    if name.is_empty() {
        return;
    }
    match jar.iter_mut().find(|(n, _)| n == name) {
        Some(entry) => entry.1 = value.to_owned(),
        None => jar.push((name.to_owned(), value.to_owned())),
    }
}

/// Cookies from a Netscape `cookies.txt`, a JSON export (a list of
/// `{name, value, domain}` objects) or a `Cookie` header line. Only google.com
/// cookies are kept from the first two, which say where each cookie belongs.
#[must_use]
pub fn parse_cookies(text: &str) -> Vec<(String, String)> {
    let mut jar = Vec::new();
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') {
        for object in json_objects(trimmed) {
            let field = |key: &str| json_field(object, key);
            let (Some(name), value) = (field("name"), field("value").unwrap_or_default()) else {
                continue;
            };
            if google_domain(&field("domain").unwrap_or_else(|| "google.com".into())) {
                insert(&mut jar, &name, &value);
            }
        }
        return jar;
    }
    if text.lines().any(|line| line.matches('\t').count() == 6) {
        for line in text.lines() {
            // curl and the export extensions mark HttpOnly cookies this way.
            let line = match line.strip_prefix("#HttpOnly_") {
                Some(rest) => rest,
                None if line.starts_with('#') => continue,
                None => line,
            };
            let parts: Vec<&str> = line.trim_end_matches(['\r', '\n']).split('\t').collect();
            if parts.len() == 7 && google_domain(parts[0]) {
                insert(&mut jar, parts[5], parts[6]);
            }
        }
        return jar;
    }
    let header = text.trim();
    let header = match header.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("cookie:") => &header[7..],
        _ => header,
    };
    for pair in header.split(';') {
        if let Some((name, value)) = pair.trim().split_once('=') {
            insert(&mut jar, name.trim(), value.trim());
        }
    }
    jar
}

/// A google.com cookie session to sign Lens requests with.
#[derive(Clone)]
pub struct GoogleIdentity {
    cookies: Vec<(String, String)>,
    /// The account's address, which the hash includes. `None` means ask
    /// [`LIST_ACCOUNTS_URL`], which `LensClient` does on first use.
    pub email: Option<String>,
    /// Which signed-in account of the jar (`X-Goog-AuthUser`).
    pub auth_user: u32,
}

impl fmt::Debug for GoogleIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GoogleIdentity {{ cookies: <{} cookies>, auth_user: {} }}",
            self.cookies.len(),
            self.auth_user
        )
    }
}

impl GoogleIdentity {
    /// From cookie pairs. Fails without a `SAPISID`, which the hash needs.
    pub fn new<N, V>(cookies: impl IntoIterator<Item = (N, V)>) -> Result<Self>
    where
        N: AsRef<str>,
        V: AsRef<str>,
    {
        let mut jar = Vec::new();
        for (name, value) in cookies {
            insert(&mut jar, name.as_ref(), value.as_ref());
        }
        if sapisid_of(&jar).is_none() {
            bail!(
                "the Google cookies have no SAPISID; export google.com's cookies while signed in"
            );
        }
        Ok(Self {
            cookies: jar,
            email: None,
            auth_user: 0,
        })
    }

    /// From a `cookies.txt`, a JSON export or a `Cookie` header line.
    pub fn from_cookie_text(text: &str) -> Result<Self> {
        Self::new(parse_cookies(text))
    }

    /// From a file holding any of what [`Self::from_cookie_text`] reads.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading the Google cookies file {}", path.display()))?;
        Self::from_cookie_text(text.trim_start_matches('\u{feff}'))
    }

    #[must_use]
    pub fn with_email(mut self, email: impl Into<String>) -> Self {
        let email = email.into();
        self.email = (!email.trim().is_empty()).then(|| email.trim().to_owned());
        self
    }

    #[must_use]
    pub fn with_auth_user(mut self, auth_user: u32) -> Self {
        self.auth_user = auth_user;
        self
    }

    /// The jar as one `Cookie` header value.
    #[must_use]
    pub fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .filter(|(n, v)| !n.is_empty() && !v.is_empty())
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn sapisid(&self) -> &str {
        sapisid_of(&self.cookies).unwrap_or_default()
    }

    /// The headers a signed request adds to [`crate::request_headers`], for
    /// the account `email`, at `now` (Unix seconds).
    #[must_use]
    pub fn headers_at(&self, email: &str, now: u64) -> Vec<(&'static str, String)> {
        vec![
            ("cookie", self.cookie_header()),
            ("origin", ORIGIN.to_owned()),
            ("x-goog-authuser", self.auth_user.to_string()),
            ("x-goog-encode-response-if-executable", "base64".to_owned()),
            (
                "authorization",
                sapisid_hash(email, self.sapisid(), ORIGIN, now),
            ),
        ]
    }

    /// [`Self::headers_at`] the current time.
    #[must_use]
    pub fn headers(&self, email: &str) -> Vec<(&'static str, String)> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.headers_at(email, now)
    }
}

/// `url` on the signed host, or `None` when it is not Google's Lens host.
///
/// A URL already on the signed host comes back as it is: a signed session's
/// [`crate::SearchSession::crupload_url`] points there, and refusing it would
/// refuse the session's own requests. A mirror is never signed for: the
/// cookies are the whole Google account and go to Google only.
#[must_use]
pub fn signed_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let at = |host: &str| {
        rest.strip_prefix(host)
            .filter(|path| path.is_empty() || path.starts_with(['/', '?']))
    };
    at(ANONYMOUS_HOST)
        .or_else(|| at(SIGNED_HOST))
        .map(|path| format!("https://{SIGNED_HOST}{path}"))
}

/// A clients6 reply as raw bytes.
///
/// Asked for base64, clients6 sends the protobuf as base64 text. An error page
/// may come unwrapped, so anything that is not strict base64 (either alphabet,
/// whitespace ignored) comes back unchanged.
#[must_use]
pub fn decode_body(body: &[u8]) -> Vec<u8> {
    base64_decode(body).unwrap_or_else(|| body.to_vec())
}

fn base64_decode(body: &[u8]) -> Option<Vec<u8>> {
    let text: Vec<u8> = body
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let data = text
        .strip_suffix(b"==")
        .or_else(|| text.strip_suffix(b"="))
        .unwrap_or(&text);
    if data.is_empty()
        || data.len() % 4 == 1
        || (text.len() != data.len() && !text.len().is_multiple_of(4))
    {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in data {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The first signed-in account's address in a [`LIST_ACCOUNTS_URL`] reply,
/// `["gaia.l.a.r", [["gaia.l.a", 1, "Name", "a@b", ...], ...]]`. It is
/// searched rather than indexed, so a shifted field does not break it.
#[must_use]
pub fn email_from_list_accounts(body: &str) -> Option<String> {
    json_strings(body).find(|s| is_address(s) && account_address(s))
}

/// The first account-like address in an HTML or script page, skipping
/// Google's own addresses and placeholders that pages carry.
#[must_use]
pub fn email_from_page(body: &str) -> Option<String> {
    let body = ["\\u0040", "\\x40", "&#64;", "&#x40;"]
        .iter()
        .fold(body.to_owned(), |text, escaped| text.replace(escaped, "@"));
    let bytes = body.as_bytes();
    let local = |c: u8| c.is_ascii_alphanumeric() || b"._%+-".contains(&c);
    let host = |c: u8| c.is_ascii_alphanumeric() || c == b'.' || c == b'-';
    for (at, _) in body.match_indices('@') {
        let start = (0..at).rev().take_while(|&i| local(bytes[i])).last();
        let end = (at + 1..bytes.len()).take_while(|&i| host(bytes[i])).last();
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
        let candidate = body[start..=end].trim_end_matches(['.', '-']);
        if is_address(candidate) && account_address(candidate) {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// `local@host.tld`, with a dotted host and an alphabetic TLD of two or more.
fn is_address(text: &str) -> bool {
    let Some((local, host)) = text.split_once('@') else {
        return false;
    };
    let tld = host.rsplit('.').next().unwrap_or_default();
    !local.is_empty()
        && host.contains('.')
        && !host.contains("..")
        && !host.starts_with('.')
        && tld.len() >= 2
        && tld.bytes().all(|c| c.is_ascii_alphabetic())
        && !text.contains(char::is_whitespace)
}

/// Not one of Google's own addresses, or a placeholder.
fn account_address(text: &str) -> bool {
    let domain = text
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    !(domain == "google.com" || domain == "example.com" || domain.ends_with(".google.com"))
}

// A JSON reader just big enough for the two shapes above, so the crate does
// not take serde_json for them.

/// One JSON string, `text` starting just after its opening quote: the
/// unescaped string and what follows the closing quote.
fn read_string(text: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = text.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, &text[i + 1..])),
            '\\' => match chars.next()?.1 {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).map(|(_, c)| c).collect();
                    out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

/// Every JSON string in `text`, in order.
fn json_strings(mut text: &str) -> impl Iterator<Item = String> + '_ {
    std::iter::from_fn(move || {
        let start = text.find('"')?;
        let (string, rest) = read_string(&text[start + 1..])?;
        text = rest;
        Some(string)
    })
}

/// The top-level objects of a JSON array, as slices. Strings are skipped
/// properly, so braces inside a cookie value cannot confuse it.
fn json_objects(text: &str) -> Vec<&str> {
    let (mut out, mut depth, mut start) = (Vec::new(), 0usize, 0usize);
    let (mut in_string, mut escaped) = (false, false);
    for (i, c) in text.char_indices() {
        if in_string {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    start = i;
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    out.push(&text[start..=i]);
                }
            }
            _ => {}
        }
    }
    out
}

/// A string field of one flat JSON object. Only a string followed by a colon
/// is a key, so a value that happens to read "name" is not mistaken for one.
fn json_field(object: &str, key: &str) -> Option<String> {
    let mut rest = object;
    loop {
        let start = rest.find('"')?;
        let (string, after) = read_string(&rest[start + 1..])?;
        let Some(value) = after.trim_start().strip_prefix(':') else {
            rest = after;
            continue;
        };
        let value = value.trim_start();
        let quoted = value.strip_prefix('"');
        if string == key {
            return quoted.and_then(read_string).map(|(s, _)| s);
        }
        rest = match quoted {
            Some(v) => read_string(v)?.1,
            None => value,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COOKIES: [(&str, &str); 3] = [
        ("SID", "sid-value"),
        ("SAPISID", "AbCdEf/123"),
        ("HSID", "h"),
    ];

    #[test]
    fn the_hash_matches_the_known_vector() {
        // The vector chrome-lens-py and lens-kmp pin too.
        assert_eq!(
            sapisid_hash("user@example.com", "AbCdEf/123", ORIGIN, 1_700_000_000),
            "SAPISIDHASH 1700000000_63f76c6071122477af7276366dbbfc60e05b8200_e"
        );
    }

    #[test]
    fn the_headers_are_the_ones_chrome_sends() {
        let identity = GoogleIdentity::new(COOKIES).unwrap().with_auth_user(1);
        let headers = identity.headers_at("user@example.com", 1_700_000_000);
        let get = |name: &str| headers.iter().find(|(n, _)| *n == name).unwrap().1.clone();
        assert_eq!(get("origin"), ORIGIN);
        assert_eq!(get("x-goog-authuser"), "1");
        assert_eq!(get("x-goog-encode-response-if-executable"), "base64");
        assert_eq!(
            get("authorization"),
            "SAPISIDHASH 1700000000_63f76c6071122477af7276366dbbfc60e05b8200_e"
        );
        assert_eq!(get("cookie"), "SID=sid-value; SAPISID=AbCdEf/123; HSID=h");
    }

    #[test]
    fn cookies_are_read_from_a_header_line() {
        assert_eq!(
            parse_cookies("Cookie: SID=a; SAPISID=b=c ;  junk"),
            vec![("SID".into(), "a".into()), ("SAPISID".into(), "b=c".into())]
        );
    }

    #[test]
    fn cookies_are_read_from_a_netscape_file_keeping_only_google_com() {
        let text = [
            "# Netscape HTTP Cookie File",
            ".google.com\tTRUE\t/\tTRUE\t0\tSAPISID\tsap",
            "#HttpOnly_.google.com\tTRUE\t/\tTRUE\t0\tSID\tsid",
            "accounts.google.com\tFALSE\t/\tTRUE\t0\tLSID\tlsid",
            ".google.co.uk\tTRUE\t/\tTRUE\t0\tNID\tnope",
            ".notgoogle.com\tTRUE\t/\tTRUE\t0\tX\tnope",
        ]
        .join("\n");
        let names: Vec<String> = parse_cookies(&text).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["SAPISID", "SID", "LSID"]);
    }

    #[test]
    fn cookies_are_read_from_a_json_export() {
        let text = r#"[{"name":"SAPISID","value":"s{a}p","domain":".google.com"},
                       {"domain":".youtube.com","name":"NID","value":"no"}]"#;
        assert_eq!(
            parse_cookies(text),
            vec![("SAPISID".into(), "s{a}p".into())]
        );

        // A value that reads like a key is still a value.
        let tricky = r#"[{"value":"name","domain":".google.com","name":"SAPISID"}]"#;
        assert_eq!(
            parse_cookies(tricky),
            vec![("SAPISID".into(), "name".into())]
        );
    }

    #[test]
    fn a_partitioned_twin_stands_in_for_a_missing_sapisid() {
        // Embedded-browser sign-ins can lack the plain cookie (seen in lens-kmp).
        for name in ["__Secure-3PAPISID", "__Secure-1PAPISID"] {
            let identity = GoogleIdentity::new([("SID", "x"), (name, "AbCdEf/123")]).unwrap();
            let headers = identity.headers_at("user@example.com", 1_700_000_000);
            assert!(headers.contains(&(
                "authorization",
                "SAPISIDHASH 1700000000_63f76c6071122477af7276366dbbfc60e05b8200_e".to_owned()
            )));
        }
    }

    #[test]
    fn signing_needs_a_sapisid() {
        assert!(GoogleIdentity::new([("SID", "x")]).is_err());
    }

    #[test]
    fn debug_shows_no_secret() {
        let text = format!(
            "{:?}",
            GoogleIdentity::new(COOKIES)
                .unwrap()
                .with_email("jo@example.com")
        );
        for secret in ["AbCdEf", "sid-value", "jo@example.com"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    #[test]
    fn only_googles_own_host_is_ever_signed_for() {
        assert_eq!(
            signed_url("https://lensfrontend-pa.googleapis.com/v1/crupload?gsessionid=x")
                .as_deref(),
            Some("https://lensfrontend-pa.clients6.google.com/v1/crupload?gsessionid=x")
        );
        // A signed session's own URL is already there; it must stay signable,
        // or the session refuses its own upload (the bug a live run found).
        let session_url = "https://lensfrontend-pa.clients6.google.com/v1/crupload?gsessionid=x";
        assert_eq!(signed_url(session_url).as_deref(), Some(session_url));
        assert_eq!(signed_url("https://mirror.example/v1/crupload"), None);
        assert_eq!(
            signed_url("https://lensfrontend-pa.clients6.google.com.evil/v1/crupload"),
            None
        );
        assert_eq!(
            signed_url("http://lensfrontend-pa.googleapis.com/v1/crupload"),
            None
        );
        assert_eq!(
            signed_url("https://lensfrontend-pa.googleapis.com.evil/v1/crupload"),
            None
        );
    }

    #[test]
    fn a_base64_reply_is_unwrapped_and_anything_else_kept() {
        let raw: Vec<u8> = (0..=255).collect();
        let standard = crate::search::base64url(&raw)
            .replace('-', "+")
            .replace('_', "/");
        let padded = format!("{standard}{}\r\n", "=".repeat((4 - standard.len() % 4) % 4));
        assert_eq!(decode_body(padded.as_bytes()), raw);
        assert_eq!(decode_body(crate::search::base64url(&raw).as_bytes()), raw);
        assert_eq!(
            decode_body(b"<html>Error 400</html>"),
            b"<html>Error 400</html>"
        );
        assert_eq!(decode_body(b""), b"");
    }

    #[test]
    fn a_page_names_the_account_but_not_googles_own_addresses() {
        let page = r#"<a href="mailto:support@google.com">help</a> noreply@accounts.google.com
            user@example.com <div data-email="jo\u0040example.org">Jo</div>."#;
        assert_eq!(email_from_page(page).as_deref(), Some("jo@example.org"));
        assert_eq!(
            email_from_page("<div>Jo</div><div>jo.doe+x@mail.example.org.</div>").as_deref(),
            Some("jo.doe+x@mail.example.org")
        );
        assert_eq!(email_from_page("<html>no one @ here</html>"), None);
    }

    #[test]
    fn the_email_is_the_first_account_listed() {
        let reply =
            r#"["gaia.l.a.r",[["gaia.l.a",1,"Jo Doe","jo@example.org","https://x",1,1,0]]]"#;
        assert_eq!(
            email_from_list_accounts(reply).as_deref(),
            Some("jo@example.org")
        );
        assert_eq!(email_from_list_accounts(r#"["gaia.l.a.r",[]]"#), None);
        assert_eq!(email_from_list_accounts("not json"), None);
    }
}
