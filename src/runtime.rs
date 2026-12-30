//! Daemon state, service configuration, locking paths, and lifecycle helpers.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const DEFAULT_SERVICE_PORT: u16 = 8765;
pub const DAEMON_FILE: &str = "daemon.json";
pub const SERVICE_FILE: &str = "service.json";
pub const LOCK_FILE: &str = "daemon.lock";
pub const LOG_FILE: &str = "daemon.log";
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;

const APP_DIR_NAME: &str = "chrome-lens-py";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// Runtime state written to `daemon.json` while a managed daemon is active.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DaemonInfo {
    pub version: String,
    pub pid: u32,
    pub transport: String,
    pub address: String,
    pub token: String,
    pub started_at: f64,
    pub managed: String,
}

/// Persistent configuration for the background service (`service.json`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ServiceConfig {
    pub port: u16,
    pub token: String,
}

/// Directory for ephemeral runtime state (`daemon.json`, `daemon.lock`, `daemon.log`).
///
/// Honors `LENS_STATE_DIR`; otherwise uses:
/// - Windows: `%LOCALAPPDATA%\chrome-lens-py`
/// - macOS: `~/Library/Caches/chrome-lens-py`
/// - Linux/other Unix: `$XDG_RUNTIME_DIR/chrome-lens-py` or `~/.cache/chrome-lens-py`
pub fn state_dir() -> PathBuf {
    if let Some(override_dir) = non_empty_env("LENS_STATE_DIR") {
        return PathBuf::from(override_dir);
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(local) = non_empty_env("LOCALAPPDATA") {
            return PathBuf::from(local).join(APP_DIR_NAME);
        }
        return std::env::temp_dir().join(APP_DIR_NAME);
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = non_empty_env("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join(APP_DIR_NAME);
        }
        return std::env::temp_dir().join(APP_DIR_NAME);
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(runtime) = non_empty_env("XDG_RUNTIME_DIR") {
            return PathBuf::from(runtime).join(APP_DIR_NAME);
        }
        if let Some(home) = non_empty_env("HOME") {
            return PathBuf::from(home).join(".cache").join(APP_DIR_NAME);
        }
        std::env::temp_dir().join(APP_DIR_NAME)
    }
}

/// Directory for persistent configuration (`service.json`).
///
/// Honors `LENS_STATE_DIR`; on Windows and macOS matches [`state_dir`],
/// and on Linux/other Unix uses `~/.cache/chrome-lens-py`.
pub fn data_dir() -> PathBuf {
    if let Some(override_dir) = non_empty_env("LENS_STATE_DIR") {
        return PathBuf::from(override_dir);
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        state_dir()
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if let Some(home) = non_empty_env("HOME") {
            return PathBuf::from(home).join(".cache").join(APP_DIR_NAME);
        }
        std::env::temp_dir().join(APP_DIR_NAME)
    }
}

pub fn daemon_file() -> PathBuf {
    state_dir().join(DAEMON_FILE)
}

pub fn service_file() -> PathBuf {
    data_dir().join(SERVICE_FILE)
}

pub fn log_file() -> PathBuf {
    state_dir().join(LOG_FILE)
}

pub fn lock_file() -> PathBuf {
    state_dir().join(LOCK_FILE)
}

fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// Current Unix timestamp in seconds with sub-second precision.
pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Generate a cryptographically random 32-byte bearer token encoded as
/// URL-safe base64 without padding.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Atomically write JSON to `path` via a temp file in the same directory.
/// On Unix, restricts file permissions to `0o600`.
pub fn write_private_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("creating directory {}", parent.display()))?;

    let payload = serde_json::to_vec_pretty(value).context("serializing JSON")?;
    let mut suffix = [0u8; 8];
    rand::rng().fill_bytes(&mut suffix);
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or("tmp");
    let tmp_name = format!(
        ".{file_name}.{}.tmp",
        suffix
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let tmp_path = parent.join(tmp_name);

    let write_result = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        let mut file: File = options
            .open(&tmp_path)
            .with_context(|| format!("creating temp file {}", tmp_path.display()))?;

        file.write_all(&payload)
            .with_context(|| format!("writing {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing {}", tmp_path.display()))?;
        drop(file);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
        }

        fs::rename(&tmp_path, path)
            .with_context(|| format!("renaming {} to {}", tmp_path.display(), path.display()))?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

pub fn read_daemon() -> Option<DaemonInfo> {
    read_json(&daemon_file())
}

pub fn remove_daemon_file() {
    let _ = fs::remove_file(daemon_file());
}

pub fn read_service_config() -> Option<ServiceConfig> {
    read_json(&service_file())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let data = fs::read(path).ok()?;
    serde_json::from_slice(&data).ok()
}

/// Read existing `service.json` or create one with default port `8765` and a
/// fresh random token. When `port_override` is `Some` and differs from the
/// stored port, updates the port while preserving the existing token.
pub fn ensure_service_config(port_override: Option<u16>) -> Result<ServiceConfig> {
    let path = service_file();
    if let Some(mut cfg) = read_json::<ServiceConfig>(&path) {
        if let Some(port) = port_override
            && port != cfg.port
        {
            cfg.port = port;
            write_private_json(&path, &cfg)?;
        }
        return Ok(cfg);
    }

    let cfg = ServiceConfig {
        port: port_override.unwrap_or(DEFAULT_SERVICE_PORT),
        token: generate_token(),
    };
    write_private_json(&path, &cfg)?;
    Ok(cfg)
}

/// Check whether a process with the given PID appears to be alive.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        const STILL_ACTIVE: u32 = 259;

        // SAFETY: OpenProcess returns a valid handle or null; we always close non-null handles.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut exit_code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut exit_code);
            CloseHandle(handle);
            ok != 0 && exit_code == STILL_ACTIVE
        }
    }

    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    #[cfg(all(not(windows), not(target_os = "linux")))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Send a lightweight `GET /health` check over TCP to `addr` (e.g. `127.0.0.1:8765`).
pub async fn http_health_check(addr: &str) -> bool {
    let result = tokio::time::timeout(HEALTH_TIMEOUT, async {
        let mut stream = TcpStream::connect(addr).await.ok()?;
        let req = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.ok()?;
        stream.flush().await.ok()?;

        let mut buf = [0u8; 256];
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        let head = std::str::from_utf8(&buf[..n]).ok()?;
        let status_line = head.lines().next()?;
        Some(status_line.contains(" 200 "))
    })
    .await;

    matches!(result, Ok(Some(true)))
}

/// Request graceful shutdown of a running daemon via `POST /v1/shutdown`.
pub async fn send_shutdown(info: &DaemonInfo) -> Result<bool> {
    let addr = info.address.clone();
    let token = info.token.clone();
    let result = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
        let mut stream = TcpStream::connect(&addr)
            .await
            .with_context(|| format!("connecting to daemon at {addr}"))?;
        let req = format!(
            "POST /v1/shutdown HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .context("sending shutdown request")?;
        stream.flush().await.context("flushing shutdown request")?;

        let mut buf = [0u8; 512];
        let n = stream
            .read(&mut buf)
            .await
            .context("reading shutdown response")?;
        if n == 0 {
            return Ok(false);
        }
        let head = String::from_utf8_lossy(&buf[..n]);
        let status_line = head.lines().next().unwrap_or("");
        Ok(status_line.contains(" 200 "))
    })
    .await;

    match result {
        Ok(inner) => inner,
        Err(_) => anyhow::bail!(
            "timed out waiting for shutdown response from {}",
            info.address
        ),
    }
}

/// Return `true` if `host` refers to a loopback address (`localhost`, `127.0.0.0/8`, `::1`).
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let unwrapped = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);

    if unwrapped.eq_ignore_ascii_case("localhost") {
        return true;
    }
    unwrapped.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Constant-time byte slice equality comparison.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let mut nonce = [0u8; 8];
        rand::rng().fill_bytes(&mut nonce);
        let hex: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        std::env::temp_dir().join(format!("chrome-lens-runtime-test-{label}-{hex}"))
    }

    #[test]
    fn generate_token_is_unique_and_url_safe() {
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a, b);
        assert_eq!(a.len(), 43); // 32 bytes base64 without padding
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
    }

    #[test]
    fn constant_time_eq_checks_content_and_length() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret2"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn is_loopback_host_handles_ipv4_ipv6_and_localhost() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.0.0.42"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("::"));
        assert!(!is_loopback_host("192.168.1.1"));
        assert!(!is_loopback_host("example.com"));
    }

    #[test]
    fn write_private_json_round_trips_and_overwrites() {
        let dir = unique_temp_dir("json");
        let path = dir.join(SERVICE_FILE);
        let cfg1 = ServiceConfig {
            port: 8765,
            token: "tok-1".to_owned(),
        };
        write_private_json(&path, &cfg1).expect("write first");
        let read1: ServiceConfig = read_json(&path).expect("read first");
        assert_eq!(read1, cfg1);

        let cfg2 = ServiceConfig {
            port: 9000,
            token: "tok-2".to_owned(),
        };
        write_private_json(&path, &cfg2).expect("write second");
        let read2: ServiceConfig = read_json(&path).expect("read second");
        assert_eq!(read2, cfg2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pid_alive_reports_current_process_and_rejects_zero() {
        assert!(!pid_alive(0));
        assert!(pid_alive(std::process::id()));
    }

    #[test]
    fn path_helpers_end_with_expected_filenames() {
        assert!(daemon_file().ends_with(DAEMON_FILE));
        assert!(service_file().ends_with(SERVICE_FILE));
        assert!(log_file().ends_with(LOG_FILE));
        assert!(lock_file().ends_with(LOCK_FILE));
    }
}
