//! ShareX custom uploader integration helpers.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

/// Display name used for the ShareX custom uploader entry.
pub const UPLOADER_NAME: &str = "Chrome Lens OCR";

/// Locates `ShareX.exe` via Windows registry and standard install locations.
pub fn find_sharex_exe() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for hive in [
            windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE,
            windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
        ] {
            for value_name in ["", "InstallPath", "Path"] {
                if let Some(dir_or_exe) = reg_read_string(hive, r"SOFTWARE\ShareX", value_name) {
                    let candidate = PathBuf::from(dir_or_exe.trim_matches('"'));
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                    let joined = candidate.join("ShareX.exe");
                    if joined.is_file() {
                        return Some(joined);
                    }
                }
            }
        }

        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(env_key) {
                let candidate = PathBuf::from(base).join("ShareX").join("ShareX.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }

        None
    }

    #[cfg(not(windows))]
    {
        None
    }
}

/// Locates the ShareX configuration directory (respecting relocated Documents folders).
pub fn find_sharex_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let key = r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders";
        if let Some(personal) = reg_read_string(
            windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
            key,
            "Personal",
        ) {
            let docs = PathBuf::from(expand_env_vars(&personal));
            let sharex_dir = docs.join("ShareX");
            if sharex_dir.is_dir() {
                return Some(sharex_dir);
            }
        }

        if let Some(home) = std::env::var_os("USERPROFILE") {
            let docs = PathBuf::from(home).join("Documents");
            let sharex_dir = docs.join("ShareX");
            if sharex_dir.is_dir() {
                return Some(sharex_dir);
            }
        }

        None
    }

    #[cfg(not(windows))]
    {
        None
    }
}

/// Builds a valid ShareX 15+ custom uploader JSON object for `/v1/ocr/raw`.
pub fn build_sxcu_json(port: u16, token: &str) -> Value {
    json!({
        "Version": "15.0.0",
        "Name": UPLOADER_NAME,
        "DestinationType": "ImageUploader",
        "RequestMethod": "POST",
        "RequestURL": format!("http://127.0.0.1:{port}/v1/ocr/raw"),
        "Headers": {
            "Authorization": format!("Bearer {token}"),
        },
        "Body": "Binary",
        "URL": "{response}",
        "ErrorMessage": "{json:error}",
    })
}

/// Writes a `.sxcu` custom uploader file atomically to `dest`.
pub fn write_uploader_sxcu(dest: &Path, port: u16, token: &str) -> Result<()> {
    let payload = serde_json::to_string_pretty(&build_sxcu_json(port, token))
        .context("failed to serialize ShareX uploader JSON")?;
    write_atomic(dest, payload.as_bytes())
}

/// Adds or updates the `Chrome Lens OCR` uploader inside `UploadersConfig.json`.
///
/// If `UploadersConfig.json` already exists, a timestamped `.bak-<unix>` backup is
/// created first. All other custom uploaders are preserved untouched.
pub fn patch_uploaders_config(config_dir: &Path, port: u16, token: &str) -> Result<PathBuf> {
    fs::create_dir_all(config_dir)
        .with_context(|| format!("failed to create directory {}", config_dir.display()))?;

    let config_path = config_dir.join("UploadersConfig.json");
    let mut root: Map<String, Value> = if config_path.exists() {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let backup_path = config_dir.join(format!("UploadersConfig.json.bak-{unix_secs}"));
        fs::copy(&config_path, &backup_path).with_context(|| {
            format!(
                "failed to back up {} to {}",
                config_path.display(),
                backup_path.display()
            )
        })?;

        let raw = fs::read_to_string(&config_path)
            .with_context(|| format!("failed to read {}", config_path.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", config_path.display()))?;
        match parsed {
            Value::Object(map) => map,
            _ => bail!("{} must contain a JSON object", config_path.display()),
        }
    } else {
        Map::new()
    };

    let list_entry = root
        .entry("CustomUploadersList")
        .or_insert_with(|| Value::Array(Vec::new()));
    let list = list_entry
        .as_array_mut()
        .context("CustomUploadersList in UploadersConfig.json is not an array")?;

    let uploader = build_sxcu_json(port, token);
    if let Some(existing) = list
        .iter_mut()
        .find(|item| item.get("Name").and_then(Value::as_str) == Some(UPLOADER_NAME))
    {
        *existing = uploader;
    } else {
        list.push(uploader);
    }

    let serialized = serde_json::to_string_pretty(&Value::Object(root))
        .context("failed to serialize UploadersConfig.json")?;
    write_atomic(&config_path, serialized.as_bytes())?;
    Ok(config_path)
}

/// Returns `true` if `ShareX.exe` appears to be running.
pub fn is_sharex_running() -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq ShareX.exe", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|out| {
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout)
                        .to_ascii_lowercase()
                        .contains("sharex.exe")
            })
            .unwrap_or(false)
    }

    #[cfg(not(windows))]
    {
        false
    }
}

fn write_atomic(dest: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let tmp_name = format!(
        ".{}.tmp-{}",
        dest.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file"),
        std::process::id()
    );
    let tmp_path = dest.with_file_name(tmp_name);
    fs::write(&tmp_path, data)
        .with_context(|| format!("failed to write temporary file {}", tmp_path.display()))?;
    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to replace {} with {}",
                dest.display(),
                tmp_path.display()
            )
        });
    }
    Ok(())
}

#[cfg(windows)]
fn reg_read_string(
    hive: windows_sys::Win32::System::Registry::HKEY,
    subkey: &str,
    value_name: &str,
) -> Option<String> {
    use std::ptr;

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut hkey: HKEY = ptr::null_mut();
    // SAFETY: `subkey_w` is NUL-terminated UTF-16 and `hkey` is a valid out pointer.
    let status = unsafe { RegOpenKeyExW(hive, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if status != ERROR_SUCCESS {
        return None;
    }

    let mut data_type: u32 = 0;
    let mut byte_len: u32 = 0;
    // SAFETY: Passing null data buffer queries the required size.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            ptr::null(),
            &mut data_type,
            ptr::null_mut(),
            &mut byte_len,
        )
    };
    if status != ERROR_SUCCESS || (data_type != REG_SZ && data_type != REG_EXPAND_SZ) {
        // SAFETY: `hkey` was opened by `RegOpenKeyExW`.
        unsafe {
            RegCloseKey(hkey);
        }
        return None;
    }

    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            ptr::null(),
            &mut data_type,
            buf.as_mut_ptr() as *mut u8,
            &mut byte_len,
        )
    };
    // SAFETY: `hkey` was opened by `RegOpenKeyExW`.
    unsafe {
        RegCloseKey(hkey);
    }

    if status != ERROR_SUCCESS {
        return None;
    }

    let len_u16 = (byte_len as usize / 2).min(buf.len());
    let slice = &buf[..len_u16];
    let trimmed = slice
        .iter()
        .position(|&c| c == 0)
        .map_or(slice, |i| &slice[..i]);
    Some(String::from_utf16_lossy(trimmed))
}

#[cfg(windows)]
fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            let mut var = String::new();
            let mut closed = false;
            for next in chars.by_ref() {
                if next == '%' {
                    closed = true;
                    break;
                }
                var.push(next);
            }
            if closed && !var.is_empty() {
                if let Some(val) = std::env::var_os(&var) {
                    out.push_str(&val.to_string_lossy());
                } else {
                    out.push('%');
                    out.push_str(&var);
                    out.push('%');
                }
            } else {
                out.push('%');
                out.push_str(&var);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "chrome_lens_ocr_sharex_test_{label}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn build_sxcu_json_produces_valid_uploader() {
        let value = build_sxcu_json(8765, "secret-token");
        assert_eq!(value["Version"], "15.0.0");
        assert_eq!(value["Name"], UPLOADER_NAME);
        assert_eq!(value["DestinationType"], "ImageUploader");
        assert_eq!(value["RequestMethod"], "POST");
        assert_eq!(value["RequestURL"], "http://127.0.0.1:8765/v1/ocr/raw");
        assert_eq!(value["Headers"]["Authorization"], "Bearer secret-token");
        assert_eq!(value["Body"], "Binary");
        assert_eq!(value["URL"], "{response}");
        assert_eq!(value["ErrorMessage"], "{json:error}");
    }

    #[test]
    fn write_uploader_sxcu_writes_json() {
        let dir = temp_dir("sxcu");
        let dest = dir.join("lens.sxcu");
        write_uploader_sxcu(&dest, 9001, "tok").unwrap();
        let parsed: Value = serde_json::from_str(&fs::read_to_string(&dest).unwrap()).unwrap();
        assert_eq!(parsed["RequestURL"], "http://127.0.0.1:9001/v1/ocr/raw");
        assert_eq!(parsed["Headers"]["Authorization"], "Bearer tok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_uploaders_config_creates_and_updates_without_clobbering() {
        let dir = temp_dir("patch");
        let config_path = dir.join("UploadersConfig.json");

        // Start with an existing uploader.
        let initial = json!({
            "CustomUploadersList": [
                {
                    "Name": "Other Uploader",
                    "RequestURL": "https://example.com/upload"
                }
            ]
        });
        fs::write(&config_path, serde_json::to_string_pretty(&initial).unwrap()).unwrap();

        // First patch adds Chrome Lens OCR and creates a backup.
        let returned = patch_uploaders_config(&dir, 8080, "first-token").unwrap();
        assert_eq!(returned, config_path);

        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("UploadersConfig.json.bak-")
            })
            .collect();
        assert!(!backups.is_empty(), "expected a .bak-<unix> backup file");

        let after_first: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        let list = after_first["CustomUploadersList"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["Name"], "Other Uploader");
        assert_eq!(list[1]["Name"], UPLOADER_NAME);
        assert_eq!(list[1]["RequestURL"], "http://127.0.0.1:8080/v1/ocr/raw");

        // Second patch updates in place without duplicating.
        patch_uploaders_config(&dir, 8081, "second-token").unwrap();
        let after_second: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        let list2 = after_second["CustomUploadersList"].as_array().unwrap();
        assert_eq!(list2.len(), 2);
        assert_eq!(list2[0]["Name"], "Other Uploader");
        assert_eq!(list2[1]["Name"], UPLOADER_NAME);
        assert_eq!(list2[1]["RequestURL"], "http://127.0.0.1:8081/v1/ocr/raw");
        assert_eq!(
            list2[1]["Headers"]["Authorization"],
            "Bearer second-token"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_uploaders_config_creates_new_file_when_missing() {
        let dir = temp_dir("fresh");
        let config_path = patch_uploaders_config(&dir, 7777, "abc").unwrap();
        assert!(config_path.exists());
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        let list = parsed["CustomUploadersList"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["Name"], UPLOADER_NAME);
        let _ = fs::remove_dir_all(&dir);
    }
}
