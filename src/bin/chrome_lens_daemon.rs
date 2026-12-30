#![cfg_attr(windows, windows_subsystem = "windows")]

//! Windowless launcher for `chrome_lens_ocr`.
//!
//! Spawns the sibling `chrome_lens_ocr` executable with `CREATE_NO_WINDOW` on
//! Windows so background autostart runs without a console window or a
//! `conhost.exe --headless` wrapper process.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn sibling_bin_name() -> &'static str {
    if cfg!(windows) {
        "chrome_lens_ocr.exe"
    } else {
        "chrome_lens_ocr"
    }
}

fn sibling_bin_path(current_exe: &Path) -> Option<PathBuf> {
    current_exe.parent().map(|dir| dir.join(sibling_bin_name()))
}

fn build_child_args(forwarded: Vec<OsString>) -> Vec<OsString> {
    let mut args = Vec::with_capacity(forwarded.len() + 2);
    if !forwarded.iter().any(|a| a == "--serve") {
        args.push(OsString::from("--serve"));
    }
    if !forwarded.iter().any(|a| a == "--service") {
        args.push(OsString::from("--service"));
    }
    args.extend(forwarded);
    args
}

fn run() -> Result<i32, std::io::Error> {
    let current_exe = std::env::current_exe()?;
    let sibling = sibling_bin_path(&current_exe).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "could not determine launcher directory",
        )
    })?;
    let args = build_child_args(std::env::args_os().skip(1).collect());

    let mut cmd = Command::new(sibling);
    cmd.args(args);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let status = cmd.status()?;
    Ok(status.code().unwrap_or(1))
}

fn main() {
    let code = run().unwrap_or(1);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_bin_name_matches_platform() {
        #[cfg(windows)]
        assert_eq!(sibling_bin_name(), "chrome_lens_ocr.exe");
        #[cfg(not(windows))]
        assert_eq!(sibling_bin_name(), "chrome_lens_ocr");
    }

    #[test]
    fn build_child_args_avoids_duplicate_service_flags() {
        let from_empty = build_child_args(vec![]);
        assert_eq!(
            from_empty,
            vec![OsString::from("--serve"), OsString::from("--service")]
        );

        let from_existing =
            build_child_args(vec![OsString::from("--serve"), OsString::from("--service")]);
        assert_eq!(
            from_existing,
            vec![OsString::from("--serve"), OsString::from("--service")]
        );

        let from_extra = build_child_args(vec![OsString::from("--port"), OsString::from("8080")]);
        assert_eq!(
            from_extra,
            vec![
                OsString::from("--serve"),
                OsString::from("--service"),
                OsString::from("--port"),
                OsString::from("8080"),
            ]
        );
    }
}
