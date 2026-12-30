//! Cross-platform clipboard copy helper.

use anyhow::Result;

/// Copies UTF-8 `text` to the system clipboard.
pub fn copy_text(text: &str) -> Result<()> {
    platform::copy_text(text)
}

#[cfg(windows)]
mod platform {
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };

    const CF_UNICODETEXT: u32 = 13;
    const OPEN_RETRIES: u32 = 5;
    const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

    struct ClipboardGuard;

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: Constructed only after a successful `OpenClipboard` call.
            unsafe {
                CloseClipboard();
            }
        }
    }

    pub fn copy_text(text: &str) -> Result<()> {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .context("clipboard text size overflow")?;

        let mut opened = false;
        for attempt in 0..OPEN_RETRIES {
            // SAFETY: Passing null associates the open clipboard with the current task.
            if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                opened = true;
                break;
            }
            if attempt + 1 < OPEN_RETRIES {
                thread::sleep(OPEN_RETRY_DELAY);
            }
        }

        if !opened {
            return Err(std::io::Error::last_os_error()).context("failed to open clipboard");
        }
        let _guard = ClipboardGuard;

        // SAFETY: Clipboard is open and guarded by `_guard`.
        if unsafe { EmptyClipboard() } == 0 {
            return Err(std::io::Error::last_os_error()).context("failed to empty clipboard");
        }

        // SAFETY: `byte_len` is non-zero (at least the trailing NUL) and fits in `usize`.
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
        if hmem.is_null() {
            return Err(std::io::Error::last_os_error())
                .context("failed to allocate clipboard buffer");
        }

        // SAFETY: `hmem` is a valid non-null global memory handle just allocated above.
        let dst = unsafe { GlobalLock(hmem) } as *mut u16;
        if dst.is_null() {
            let err = std::io::Error::last_os_error();
            // SAFETY: `SetClipboardData` has not taken ownership of `hmem`.
            unsafe {
                GlobalFree(hmem);
            }
            return Err(err).context("failed to lock clipboard buffer");
        }

        // SAFETY: `dst` points to at least `byte_len` writable bytes and does not overlap `wide`.
        unsafe {
            ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            GlobalUnlock(hmem);
        }

        // SAFETY: `hmem` is a valid unlocked GMEM_MOVEABLE block containing NUL-terminated UTF-16.
        // If `SetClipboardData` succeeds, the OS takes ownership of `hmem`.
        let res = unsafe { SetClipboardData(CF_UNICODETEXT, hmem) };
        if res.is_null() {
            let err = std::io::Error::last_os_error();
            // SAFETY: `SetClipboardData` failed, so we still own `hmem`.
            unsafe {
                GlobalFree(hmem);
            }
            bail!("failed to set clipboard data: {err}");
        }

        Ok(())
    }
}

#[cfg(not(windows))]
mod platform {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use anyhow::{Context, Result, bail};

    fn run_clipboard_tool(program: &str, args: &[&str], text: &str) -> Result<bool> {
        let mut child = match Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err).with_context(|| format!("failed to spawn {program}")),
        };

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .with_context(|| format!("failed to write to {program}"))?;
        }

        let status = child
            .wait()
            .with_context(|| format!("failed to wait for {program}"))?;
        if !status.success() {
            bail!("{program} exited with status {status}");
        }
        Ok(true)
    }

    pub fn copy_text(text: &str) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            if run_clipboard_tool("pbcopy", &[], text)? {
                return Ok(());
            }
            bail!("pbcopy not found on PATH");
        }

        #[cfg(not(target_os = "macos"))]
        {
            let candidates: &[(&str, &[&str])] = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                &[
                    ("wl-copy", &[]),
                    ("xclip", &["-selection", "clipboard"]),
                    ("xsel", &["--clipboard", "--input"]),
                ]
            } else {
                &[
                    ("xclip", &["-selection", "clipboard"]),
                    ("xsel", &["--clipboard", "--input"]),
                    ("wl-copy", &[]),
                ]
            };

            let mut last_err = None;
            for (program, args) in candidates {
                match run_clipboard_tool(program, args, text) {
                    Ok(true) => return Ok(()),
                    Ok(false) => continue,
                    Err(err) => last_err = Some(err),
                }
            }

            if let Some(err) = last_err {
                return Err(err);
            }
            bail!("no clipboard tool found (tried wl-copy, xclip, xsel)");
        }
    }
}
