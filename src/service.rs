//! Login autostart service manager for `chrome_lens_ocr`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Shortcut filename placed in the Windows Startup folder.
pub const SHORTCUT_NAME: &str = "Chrome Lens OCR daemon.lnk";
/// systemd user unit base name on Linux.
pub const SERVICE_NAME: &str = "chrome-lens-ocr";
/// LaunchAgent label on macOS.
pub const LAUNCH_AGENT_LABEL: &str = "com.bropines.chrome-lens-ocr";

/// Returns the platform-specific login item path.
pub fn login_item_path() -> PathBuf {
    #[cfg(windows)]
    {
        let appdata = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|home| PathBuf::from(home).join("AppData").join("Roaming"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        appdata
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join(SHORTCUT_NAME)
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        config_dir
            .join("systemd")
            .join("user")
            .join(format!("{SERVICE_NAME}.service"))
    }
}

/// Renders a systemd user service unit file.
pub fn render_systemd_unit(exe: &Path, args: &[&str]) -> String {
    let mut exec_parts = Vec::with_capacity(args.len() + 1);
    exec_parts.push(systemd_quote(&exe.to_string_lossy()));
    for arg in args {
        exec_parts.push(systemd_quote(arg));
    }
    let exec_start = exec_parts.join(" ");

    format!(
        "[Unit]\n\
         Description=Chrome Lens OCR daemon\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

/// Renders a macOS LaunchAgent property list (`.plist`).
pub fn render_launch_agent(exe: &Path, args: &[&str], log_path: &Path) -> String {
    let mut program_args = String::new();
    program_args.push_str(&format!(
        "        <string>{}</string>\n",
        xml_escape(&exe.to_string_lossy())
    ));
    for arg in args {
        program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }
    let escaped_log = xml_escape(&log_path.to_string_lossy());

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
             <key>Label</key>\n\
             <string>{LAUNCH_AGENT_LABEL}</string>\n\
             <key>ProgramArguments</key>\n\
             <array>\n\
         {program_args}    </array>\n\
             <key>RunAtLoad</key>\n\
             <true/>\n\
             <key>KeepAlive</key>\n\
             <dict>\n\
                 <key>SuccessfulExit</key>\n\
                 <false/>\n\
             </dict>\n\
             <key>StandardOutPath</key>\n\
             <string>{escaped_log}</string>\n\
             <key>StandardErrorPath</key>\n\
             <string>{escaped_log}</string>\n\
         </dict>\n\
         </plist>\n"
    )
}

/// Installs the login autostart item for `exe` and returns its path.
pub fn install_service(exe: &Path) -> Result<PathBuf> {
    let target = login_item_path();
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    #[cfg(windows)]
    {
        install_windows_shortcut(&target, exe)?;
    }

    #[cfg(target_os = "macos")]
    {
        let log_path = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Library")
            .join("Logs")
            .join(format!("{SERVICE_NAME}.log"));
        let plist = render_launch_agent(exe, &["--serve", "--service"], &log_path);
        fs::write(&target, plist)
            .with_context(|| format!("failed to write {}", target.display()))?;
        bootstrap_launch_agent(&target)?;
    }

    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let unit = render_systemd_unit(exe, &["--serve", "--service"]);
        fs::write(&target, unit)
            .with_context(|| format!("failed to write {}", target.display()))?;
        #[cfg(target_os = "linux")]
        enable_systemd_unit()?;
    }

    Ok(target)
}

/// Removes the login autostart item if present. Returns `true` if a file was removed.
pub fn uninstall_service() -> Result<bool> {
    let path = login_item_path();
    if !path.exists() {
        return Ok(false);
    }

    #[cfg(target_os = "linux")]
    disable_systemd_unit();

    #[cfg(target_os = "macos")]
    bootout_launch_agent(&path);

    fs::remove_file(&path).with_context(|| format!("failed to remove {}", path.display()))?;

    #[cfg(target_os = "linux")]
    reload_systemd_user();

    Ok(true)
}

/// Returns `true` if the login autostart item exists on disk.
pub fn is_installed() -> bool {
    login_item_path().exists()
}

/// Selects the Windows Startup shortcut target and arguments for `exe`.
///
/// Prefers a sibling windowless `chrome_lens_daemon.exe` launcher when present
/// so no `conhost.exe --headless` wrapper process is spawned at login.
#[cfg(any(windows, test))]
fn windows_launch_target(exe: &Path) -> (PathBuf, Vec<String>) {
    if let Some(dir) = exe.parent() {
        let daemon = dir.join("chrome_lens_daemon.exe");
        if daemon.exists() {
            return (daemon, vec!["--serve".into(), "--service".into()]);
        }
    }

    let conhost = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join("conhost.exe"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("conhost.exe"));
    let exe_arg = format!("\"{}\"", exe.to_string_lossy());
    (
        conhost,
        vec![
            "--headless".into(),
            exe_arg,
            "--serve".into(),
            "--service".into(),
        ],
    )
}

#[cfg(windows)]
fn install_windows_shortcut(shortcut_path: &Path, exe: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    use anyhow::bail;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let (target_path, args) = windows_launch_target(exe);
    let arguments = args.join(" ");
    let work_dir = exe
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let script = format!(
        "$ws = New-Object -ComObject WScript.Shell; \
         $s = $ws.CreateShortcut({}); \
         $s.TargetPath = {}; \
         $s.Arguments = {}; \
         $s.WorkingDirectory = {}; \
         $s.WindowStyle = 7; \
         $s.Description = 'Chrome Lens OCR background daemon'; \
         $s.Save()",
        ps_quote(&shortcut_path.to_string_lossy()),
        ps_quote(&target_path.to_string_lossy()),
        ps_quote(&arguments),
        ps_quote(&work_dir),
    );

    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("failed to invoke powershell to create Startup shortcut")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "powershell failed to create Startup shortcut (status {}): {}",
            output.status,
            stderr.trim()
        );
    }

    if !shortcut_path.exists() {
        bail!("shortcut was not created at {}", shortcut_path.display());
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn enable_systemd_unit() -> Result<()> {
    let unit_name = format!("{SERVICE_NAME}.service");
    let commands: [&[&str]; 2] = [
        &["--user", "daemon-reload"],
        &["--user", "enable", "--now", unit_name.as_str()],
    ];
    for args in commands {
        match std::process::Command::new("systemctl").args(args).output() {
            Ok(output) if output.status.success() => {}
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stderr = stderr.trim();
                if is_systemd_unavailable(stderr) {
                    eprintln!(
                        "warning: systemd user session unavailable; skipped `systemctl {}`: {stderr}",
                        args.join(" ")
                    );
                    return Ok(());
                }
                anyhow::bail!(
                    "`systemctl {}` failed (status {}): {stderr}",
                    args.join(" "),
                    output.status
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("warning: `systemctl` not found; skipped enabling {unit_name}");
                return Ok(());
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to run `systemctl {}`", args.join(" ")));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn disable_systemd_unit() {
    let unit_name = format!("{SERVICE_NAME}.service");
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", unit_name.as_str()])
        .output();
}

#[cfg(target_os = "linux")]
fn reload_systemd_user() {
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .output();
}

#[cfg(any(target_os = "linux", test))]
fn is_systemd_unavailable(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("failed to connect to bus")
        || lower.contains("failed to connect to user scope bus")
        || lower.contains("no such file or directory")
        || lower.contains("system has not been booted with systemd")
        || lower.contains("not supported")
}

#[cfg(target_os = "macos")]
fn bootstrap_launch_agent(plist_path: &Path) -> Result<()> {
    let domain = current_gui_domain()?;

    // Ignore non-zero status if the agent is not currently loaded.
    let _ = std::process::Command::new("launchctl")
        .arg("bootout")
        .arg(&domain)
        .arg(plist_path)
        .output();

    let output = std::process::Command::new("launchctl")
        .arg("bootstrap")
        .arg(&domain)
        .arg(plist_path)
        .output()
        .with_context(|| {
            format!(
                "failed to invoke `launchctl bootstrap {domain} {}`",
                plist_path.display()
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "`launchctl bootstrap {domain} {}` failed (status {}): {}",
            plist_path.display(),
            output.status,
            stderr.trim()
        );
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn bootout_launch_agent(plist_path: &Path) {
    if let Ok(domain) = current_gui_domain() {
        let _ = std::process::Command::new("launchctl")
            .arg("bootout")
            .arg(&domain)
            .arg(plist_path)
            .output();
    }
}

#[cfg(target_os = "macos")]
fn current_gui_domain() -> Result<String> {
    let output = std::process::Command::new("id")
        .arg("-u")
        .output()
        .context("failed to run `id -u` to determine macOS GUI domain")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "`id -u` failed (status {}): {}",
            output.status,
            stderr.trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    format_gui_domain(&stdout)
}

#[cfg(any(target_os = "macos", test))]
fn format_gui_domain(uid: &str) -> Result<String> {
    let trimmed = uid.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_digit()) {
        anyhow::bail!("invalid numeric uid from `id -u`: {trimmed:?}");
    }
    Ok(format!("gui/{trimmed}"))
}

#[cfg(windows)]
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn systemd_quote(value: &str) -> String {
    if value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$'))
    {
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "$$");
        format!("\"{escaped}\"")
    } else {
        value.to_owned()
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn constants_match_expected_names() {
        assert_eq!(SHORTCUT_NAME, "Chrome Lens OCR daemon.lnk");
        assert_eq!(SERVICE_NAME, "chrome-lens-ocr");
        assert_eq!(LAUNCH_AGENT_LABEL, "com.bropines.chrome-lens-ocr");
    }

    #[test]
    fn login_item_path_ends_with_expected_filename() {
        let path = login_item_path();
        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap();
        #[cfg(windows)]
        assert_eq!(file_name, SHORTCUT_NAME);
        #[cfg(target_os = "macos")]
        assert_eq!(file_name, format!("{LAUNCH_AGENT_LABEL}.plist"));
        #[cfg(all(not(windows), not(target_os = "macos")))]
        assert_eq!(file_name, format!("{SERVICE_NAME}.service"));
    }

    #[test]
    fn render_systemd_unit_quotes_paths_with_spaces() {
        let unit = render_systemd_unit(
            Path::new("/opt/my tools/chrome_lens_ocr"),
            &["--serve", "--service"],
        );
        assert!(unit.contains("[Unit]"));
        assert!(unit.contains("[Service]"));
        assert!(unit.contains("ExecStart=\"/opt/my tools/chrome_lens_ocr\" --serve --service"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn render_launch_agent_escapes_xml() {
        let plist = render_launch_agent(
            Path::new("/Users/a&b/bin/chrome_lens_ocr"),
            &["--serve", "--service"],
            Path::new("/Users/a&b/Library/Logs/lens.log"),
        );
        assert!(plist.contains(&format!("<string>{LAUNCH_AGENT_LABEL}</string>")));
        assert!(plist.contains("<string>/Users/a&amp;b/bin/chrome_lens_ocr</string>"));
        assert!(plist.contains("<string>--serve</string>"));
        assert!(plist.contains("<string>--service</string>"));
        assert!(plist.contains("<string>/Users/a&amp;b/Library/Logs/lens.log</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
    }

    #[test]
    fn detects_unavailable_systemd_user_session() {
        assert!(is_systemd_unavailable(
            "Failed to connect to bus: No medium found"
        ));
        assert!(is_systemd_unavailable(
            "System has not been booted with systemd as init system"
        ));
        assert!(!is_systemd_unavailable(
            "Failed to enable unit: Invalid argument"
        ));
    }

    #[test]
    fn formats_macos_gui_domain() {
        assert_eq!(format_gui_domain("501\n").unwrap(), "gui/501");
        assert!(format_gui_domain("").is_err());
        assert!(format_gui_domain("not-a-uid").is_err());
    }

    #[test]
    fn windows_launch_target_prefers_daemon_sibling() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("chrome_lens_ocr_svc_test_{unique}"));
        fs::create_dir_all(&dir).unwrap();

        let exe = dir.join("chrome_lens_ocr.exe");
        let (fallback_target, fallback_args) = windows_launch_target(&exe);
        assert!(
            fallback_target
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with("conhost.exe")
        );
        assert_eq!(fallback_args[0], "--headless");
        assert_eq!(fallback_args[1], format!("\"{}\"", exe.to_string_lossy()));
        assert_eq!(&fallback_args[2..], ["--serve", "--service"]);

        let daemon = dir.join("chrome_lens_daemon.exe");
        fs::write(&daemon, b"").unwrap();
        let (preferred_target, preferred_args) = windows_launch_target(&exe);
        assert_eq!(preferred_target, daemon);
        assert_eq!(preferred_args, vec!["--serve", "--service"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
