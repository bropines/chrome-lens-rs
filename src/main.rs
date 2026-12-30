//! Standalone CLI and local HTTP daemon for `chrome_lens_ocr`.
//!
//! Run `chrome_lens_ocr --help` for full usage. Set `RUST_LOG=debug` to inspect
//! requests.

mod clipboard;
#[allow(dead_code)]
mod config;
mod formats;
#[allow(dead_code)]
mod overlay;
#[allow(dead_code)]
mod retry;
#[allow(dead_code)]
mod runtime;
mod server;
#[allow(dead_code)]
mod service;
#[allow(dead_code)]
mod sharex;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Result;
// Re-exported at crate root so `formats.rs` can reference `crate::Page`, etc.
#[allow(unused_imports)]
use chrome_lens_ocr::{
    CoordinateType, GeometryData, GoogleIdentity, LensClient, Line, Page, Paragraph, ScanOptions,
    SearchRequest, Selection, Translation, Word,
};

use config::Settings;
use formats::{FormatOptions, OutputFormat};
use server::ServerConfig;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXIT_PARTIAL: u8 = 2;
const EXIT_USAGE: u8 = 64;

const USAGE: &str = "\
usage:
  chrome_lens_ocr <image...> [options]
  chrome_lens_ocr serve [--service | --auto] [--host H] [--port P] [--token T] [--allow-origin O]
  chrome_lens_ocr daemon [status | stop]
  chrome_lens_ocr service [install | uninstall | status]
  chrome_lens_ocr sharex [--mode uploader] [--port P]
  chrome_lens_ocr config [show | path]
  chrome_lens_ocr status
  chrome_lens_ocr version

OCR / translate options:
  --lang <code>           OCR language (omitted = not stated, like Chromium)
  -t, --to, --translate   Target language for translation
  --from, --translate-from Source language for translation (omitted = detect)
  --flatten               Flatten alpha onto white instead of contrast pick
  --proxy <url>           HTTP/HTTPS/SOCKS proxy URL (overrides config.json / LENS_PROXY)
  --api-key <key>         Override Google Lens API key
  --format <fmt>          Output format: text | json | jsonl | oneline | hocr | tsv
  --oneline               Shorthand for --format oneline
  -b, --output-blocks     Group output by paragraph blocks (text format)
  -ol, --output-lines     Output one line per detected line (text format)
  --get-coords            Include normalized geometry coordinates (json format)
  -sx, --sharex           Copy recognized/translated text to clipboard
  -q, --quiet             Suppress metadata lines on stderr
  --concurrency <n>       Max concurrent scans for multiple images (1..=30)
  --search                Search the web with the image and print the results URL
  --ask <text>            With --search: ask AI Mode about the image
  --google-cookies <file> Sign requests in using cookies.txt or JSON export
  --google-email <addr>   Account e-mail (looked up from cookies if omitted)
  --config-file <path>    Alternate config.json path
  -V, --version           Print version and exit
";

#[allow(clippy::large_enum_variant)]
enum Command {
    Version,
    Help,
    Status,
    Config {
        show: bool,
        path_only: bool,
    },
    Daemon {
        action: String,
    },
    Service {
        action: String,
    },
    ShareX {
        port: Option<u16>,
        mode: String,
    },
    Serve {
        service: bool,
        auto: bool,
        host: String,
        port: Option<u16>,
        token: Option<String>,
        allowed_origins: Vec<String>,
        idle_timeout_secs: Option<u64>,
        config_file: Option<PathBuf>,
        proxy: Option<String>,
        api_key: Option<String>,
    },
    Scan(ScanArgs),
}

struct ScanArgs {
    images: Vec<String>,
    options: ScanOptions,
    search: bool,
    ask: Option<String>,
    cli_settings: Settings,
    config_file: Option<PathBuf>,
    format: Option<OutputFormat>,
    output_blocks: bool,
    output_lines: bool,
    get_coords: bool,
    quiet: bool,
    sharex_copy: bool,
    translate_out: Option<PathBuf>,
}

fn next_value(argv: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    argv.next().ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_args() -> Result<Command, String> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.is_empty() {
        return Ok(Command::Help);
    }

    match raw[0].as_str() {
        "-h" | "--help" | "help" => return Ok(Command::Help),
        "-V" | "--version" | "version" => return Ok(Command::Version),
        "status" | "--daemon-status" => return Ok(Command::Status),
        "--daemon-stop" => {
            return Ok(Command::Daemon {
                action: "stop".to_owned(),
            });
        }
        "--install-service" => {
            return Ok(Command::Service {
                action: "install".to_owned(),
            });
        }
        "--uninstall-service" => {
            return Ok(Command::Service {
                action: "uninstall".to_owned(),
            });
        }
        "daemon" => {
            let action = raw.get(1).cloned().unwrap_or_else(|| "status".to_owned());
            return Ok(Command::Daemon { action });
        }
        "service" => {
            let action = raw.get(1).cloned().unwrap_or_else(|| "status".to_owned());
            return Ok(Command::Service { action });
        }
        "config" => {
            let sub = raw.get(1).map(String::as_str).unwrap_or("show");
            return Ok(Command::Config {
                show: sub == "show",
                path_only: sub == "path",
            });
        }
        "sharex" | "--setup-sharex" => {
            let mut port = None;
            let mut mode = "uploader".to_owned();
            let mut it = raw.into_iter().skip(1);
            while let Some(arg) = it.next() {
                match arg.as_str() {
                    "--port" => {
                        let v = next_value(&mut it, "--port")?;
                        port = Some(v.parse::<u16>().map_err(|_| format!("invalid port: {v}"))?);
                    }
                    "--mode" => mode = next_value(&mut it, "--mode")?,
                    other => return Err(format!("unknown sharex option {other}")),
                }
            }
            return Ok(Command::ShareX { port, mode });
        }
        "serve" | "--serve" => return parse_serve_args(raw.into_iter().skip(1)),
        _ => {}
    }

    // Legacy flag form where --serve appears anywhere.
    if raw.iter().any(|a| a == "--serve") {
        let filtered = raw.into_iter().filter(|a| a != "--serve");
        return parse_serve_args(filtered);
    }

    let mut images = Vec::new();
    let mut options = ScanOptions::default();
    let mut cli_settings = Settings::default();
    let mut config_file = None;
    let mut search = false;
    let mut ask = None;
    let mut format = None;
    let mut output_blocks = false;
    let mut output_lines = false;
    let mut get_coords = false;
    let mut quiet = false;
    let mut sharex_copy = false;
    let mut translate_out = None;

    let mut argv = raw.into_iter();
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--lang" => {
                let v = next_value(&mut argv, "--lang")?;
                options.ocr_language = Some(v.clone());
                cli_settings.ocr_language = Some(v);
            }
            "-t" | "--to" | "--translate" => {
                let v = next_value(&mut argv, &arg)?;
                options.target_language = Some(v.clone());
                cli_settings.target_lang = Some(v);
            }
            "--from" | "--translate-from" => {
                let v = next_value(&mut argv, &arg)?;
                options.source_language = Some(v.clone());
                cli_settings.source_lang = Some(v);
            }
            "--flatten" => {
                options.alpha_mode = chrome_lens_ocr::image_processor::AlphaMode::Flatten;
            }
            "--proxy" => cli_settings.proxy = Some(next_value(&mut argv, "--proxy")?),
            "--api-key" => cli_settings.api_key = Some(next_value(&mut argv, "--api-key")?),
            "--format" => {
                let v = next_value(&mut argv, "--format")?;
                format = Some(OutputFormat::parse(&v).ok_or_else(|| {
                    format!("unknown format {v}; expected text|json|jsonl|oneline|hocr|tsv")
                })?);
            }
            "--oneline" => format = Some(OutputFormat::Oneline),
            "-b" | "--output-blocks" => output_blocks = true,
            "-ol" | "--output-lines" => output_lines = true,
            "--get-coords" => get_coords = true,
            "-q" | "--quiet" => quiet = true,
            "-sx" | "--sharex" => sharex_copy = true,
            "-to" | "--translate-out" => {
                translate_out = Some(PathBuf::from(next_value(&mut argv, &arg)?));
            }
            "--concurrency" => {
                let v = next_value(&mut argv, "--concurrency")?;
                let n = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid concurrency: {v}"))?;
                cli_settings.concurrency = Some(n.clamp(1, 30));
            }
            "--search" => search = true,
            "--ask" => ask = Some(next_value(&mut argv, "--ask")?),
            "--google-cookies" => {
                cli_settings.google_cookies = Some(next_value(&mut argv, "--google-cookies")?);
            }
            "--google-email" => {
                cli_settings.google_email = Some(next_value(&mut argv, "--google-email")?);
            }
            "--config-file" => {
                config_file = Some(PathBuf::from(next_value(&mut argv, "--config-file")?));
            }
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            other if other.starts_with('-') => return Err(format!("unknown option {other}")),
            other => images.push(other.to_owned()),
        }
    }

    if ask.is_some() && !search {
        return Err("--ask goes with --search".to_owned());
    }
    if images.is_empty() {
        return Err("no image given".to_owned());
    }

    Ok(Command::Scan(ScanArgs {
        images,
        options,
        search,
        ask,
        cli_settings,
        config_file,
        format,
        output_blocks,
        output_lines,
        get_coords,
        quiet,
        sharex_copy,
        translate_out,
    }))
}

fn parse_serve_args(mut it: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut service = false;
    let mut auto = false;
    let mut host = "127.0.0.1".to_owned();
    let mut port = None;
    let mut token = None;
    let mut allowed_origins = Vec::new();
    let mut idle_timeout_secs = None;
    let mut config_file = None;
    let mut proxy = None;
    let mut api_key = None;

    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--service" => service = true,
            "--auto" => auto = true,
            "--host" => host = next_value(&mut it, "--host")?,
            "--port" => {
                let v = next_value(&mut it, "--port")?;
                port = Some(v.parse::<u16>().map_err(|_| format!("invalid port: {v}"))?);
            }
            "--token" => token = Some(next_value(&mut it, "--token")?),
            "--allow-origin" => allowed_origins.push(next_value(&mut it, "--allow-origin")?),
            "--idle-timeout" | "--daemon-idle-timeout" => {
                let v = next_value(&mut it, &arg)?;
                idle_timeout_secs = Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("invalid idle timeout: {v}"))?,
                );
            }
            "--config-file" => {
                config_file = Some(PathBuf::from(next_value(&mut it, "--config-file")?))
            }
            "--proxy" => proxy = Some(next_value(&mut it, "--proxy")?),
            "--api-key" => api_key = Some(next_value(&mut it, "--api-key")?),
            "-h" | "--help" => return Ok(Command::Help),
            other => return Err(format!("unknown serve option {other}")),
        }
    }

    Ok(Command::Serve {
        service,
        auto,
        host,
        port,
        token,
        allowed_origins,
        idle_timeout_secs,
        config_file,
        proxy,
        api_key,
    })
}

fn build_client(settings: &Settings) -> Result<LensClient> {
    let api_key = settings.api_key.clone();
    let mut client = match settings.proxy.as_deref() {
        Some(proxy) if !proxy.trim().is_empty() => {
            LensClient::new_with_proxy(api_key, Some(proxy.trim()))?
        }
        _ => LensClient::new(api_key),
    };
    if let Some(cookies_path) = &settings.google_cookies {
        let identity = GoogleIdentity::from_file(cookies_path)?;
        let identity = match &settings.google_email {
            Some(email) => identity.with_email(email),
            None => identity,
        };
        client = client.with_identity(identity);
    }
    Ok(client)
}

async fn cmd_status() -> ExitCode {
    println!("chrome_lens_ocr {VERSION}");
    println!("config:  {}", config::default_config_path().display());
    println!("state:   {}", runtime::state_dir().display());
    println!(
        "service: {}",
        if service::is_installed() {
            format!("installed ({})", service::login_item_path().display())
        } else {
            "not installed".to_owned()
        }
    );
    match runtime::read_daemon() {
        Some(info) if runtime::pid_alive(info.pid) => {
            let ok = runtime::http_health_check(&info.address).await;
            println!(
                "daemon:  running (pid {}, {}, {})",
                info.pid,
                info.address,
                if ok { "healthy" } else { "not answering" }
            );
        }
        Some(info) => {
            println!("daemon:  stale record (pid {} is not alive)", info.pid);
        }
        None => {
            println!("daemon:  not running");
        }
    }
    ExitCode::SUCCESS
}

async fn cmd_daemon(action: &str) -> ExitCode {
    match action {
        "status" => cmd_status().await,
        "start" => {
            if let Some(info) = runtime::read_daemon()
                && runtime::pid_alive(info.pid)
                && runtime::http_health_check(&info.address).await
            {
                println!(
                    "daemon: already running (pid {}, {})",
                    info.pid, info.address
                );
                return ExitCode::SUCCESS;
            }
            let Ok(exe) = std::env::current_exe() else {
                eprintln!("chrome_lens_ocr: could not determine current executable path");
                return ExitCode::FAILURE;
            };
            let mut cmd = std::process::Command::new(&exe);
            cmd.args(["--serve", "--service"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            if let Err(err) = cmd.spawn() {
                eprintln!("chrome_lens_ocr: failed to spawn daemon: {err}");
                return ExitCode::FAILURE;
            }
            for _ in 0..30 {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                if let Some(info) = runtime::read_daemon()
                    && runtime::http_health_check(&info.address).await
                {
                    println!("daemon: started (pid {}, {})", info.pid, info.address);
                    return ExitCode::SUCCESS;
                }
            }
            eprintln!("chrome_lens_ocr: daemon spawned but did not answer /health in time");
            ExitCode::FAILURE
        }
        "restart" => {
            if let Some(info) = runtime::read_daemon()
                && runtime::pid_alive(info.pid)
            {
                let _ = runtime::send_shutdown(&info).await;
                for _ in 0..20 {
                    if !runtime::pid_alive(info.pid) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            Box::pin(cmd_daemon("start")).await
        }
        "stop" => match runtime::read_daemon() {
            Some(info) => match runtime::send_shutdown(&info).await {
                Ok(true) => {
                    println!("daemon stopped (pid {})", info.pid);
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    eprintln!("chrome_lens_ocr: daemon did not accept shutdown");
                    ExitCode::FAILURE
                }
                Err(err) => {
                    eprintln!("chrome_lens_ocr: {err:#}");
                    ExitCode::FAILURE
                }
            },
            None => {
                println!("daemon: not running");
                ExitCode::SUCCESS
            }
        },
        other => {
            eprintln!(
                "chrome_lens_ocr: unknown daemon action '{other}' (expected status|start|stop|restart)"
            );
            ExitCode::from(EXIT_USAGE)
        }
    }
}

fn cmd_service(action: &str) -> ExitCode {
    match action {
        "install" => {
            let Ok(exe) = std::env::current_exe() else {
                eprintln!("chrome_lens_ocr: could not determine current executable path");
                return ExitCode::FAILURE;
            };
            match runtime::ensure_service_config(None) {
                Ok(cfg) => println!(
                    "service config: port {} ({})",
                    cfg.port,
                    runtime::service_file().display()
                ),
                Err(err) => {
                    eprintln!("chrome_lens_ocr: {err:#}");
                    return ExitCode::FAILURE;
                }
            }
            match service::install_service(&exe) {
                Ok(path) => {
                    println!("service installed: {}", path.display());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("chrome_lens_ocr: {err:#}");
                    ExitCode::FAILURE
                }
            }
        }
        "uninstall" => match service::uninstall_service() {
            Ok(true) => {
                println!("service removed");
                ExitCode::SUCCESS
            }
            Ok(false) => {
                println!("service was not installed");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("chrome_lens_ocr: {err:#}");
                ExitCode::FAILURE
            }
        },
        "status" => {
            if service::is_installed() {
                println!("installed: {}", service::login_item_path().display());
            } else {
                println!("not installed");
            }
            ExitCode::SUCCESS
        }
        other => {
            eprintln!(
                "chrome_lens_ocr: unknown service action '{other}' (expected install|uninstall|status)"
            );
            ExitCode::from(EXIT_USAGE)
        }
    }
}

fn cmd_sharex(port_override: Option<u16>, mode: &str) -> ExitCode {
    let cfg = match runtime::ensure_service_config(port_override) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("chrome_lens_ocr: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    let Some(config_dir) = sharex::find_sharex_config_dir() else {
        eprintln!("chrome_lens_ocr: could not locate ShareX config directory");
        return ExitCode::FAILURE;
    };
    if mode == "sxcu" {
        let dest = config_dir.join("Chrome Lens OCR.sxcu");
        return match sharex::write_uploader_sxcu(&dest, cfg.port, &cfg.token) {
            Ok(()) => {
                println!("wrote {}", dest.display());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("chrome_lens_ocr: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    match sharex::patch_uploaders_config(&config_dir, cfg.port, &cfg.token) {
        Ok(path) => {
            println!("patched {} (port {})", path.display(), cfg.port);
            if sharex::is_sharex_running() {
                eprintln!("[note: ShareX is running; restart it to reload UploadersConfig.json]");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("chrome_lens_ocr: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_config(show: bool, path_only: bool) -> ExitCode {
    let path = config::default_config_path();
    if path_only {
        println!("{}", path.display());
        return ExitCode::SUCCESS;
    }
    if show {
        match Settings::resolve(&Settings::default(), Some(&path)) {
            Ok(s) => match serde_json::to_string_pretty(&s) {
                Ok(text) => {
                    println!("{text}");
                    return ExitCode::SUCCESS;
                }
                Err(err) => {
                    eprintln!("chrome_lens_ocr: {err:#}");
                    return ExitCode::FAILURE;
                }
            },
            Err(err) => {
                eprintln!("chrome_lens_ocr: {err:#}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

async fn cmd_scan(args: ScanArgs) -> ExitCode {
    let settings = match Settings::resolve(&args.cli_settings, args.config_file.as_deref()) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("chrome_lens_ocr: {err:#}");
            return ExitCode::FAILURE;
        }
    };

    let client = match build_client(&settings) {
        Ok(c) => Arc::new(c),
        Err(err) => {
            eprintln!("chrome_lens_ocr: {err:#}");
            return ExitCode::FAILURE;
        }
    };

    let mut options = args.options;
    if options.ocr_language.is_none() {
        options.ocr_language = settings.ocr_language.clone();
    }
    if options.target_language.is_none() {
        options.target_language = settings.target_lang.clone();
    }
    if options.source_language.is_none() {
        options.source_language = settings.source_lang.clone();
    }

    if args.search {
        let image = &args.images[0];
        let mut request = SearchRequest::new(Selection::WholeImage);
        if let Some(question) = args.ask {
            request = request.ask(question);
        }
        return match client.search_path(image, &options, request).await {
            Ok(found) => {
                println!("{}", found.url);
                if !args.quiet {
                    eprintln!(
                        "[{} object(s) detected; the link is good for about half an hour]",
                        found.objects.len()
                    );
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("chrome_lens_ocr: {error:#}");
                ExitCode::FAILURE
            }
        };
    }

    let fmt = args
        .format
        .or_else(|| settings.format.as_deref().and_then(OutputFormat::parse))
        .unwrap_or(OutputFormat::Text);
    let quiet = args.quiet || settings.quiet.unwrap_or(false);
    let sharex_copy = args.sharex_copy || settings.sharex.unwrap_or(false);
    let multi = args.images.len() > 1;
    let concurrency = settings.concurrency.unwrap_or(4).clamp(1, 30);

    let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));
    let mut handles = Vec::with_capacity(args.images.len());
    for img in args.images {
        let client = Arc::clone(&client);
        let opts = options.clone();
        let sem = Arc::clone(&sem);
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire().await.expect("semaphore closed");
            let res = client.scan_path(&img, &opts).await;
            (img, res)
        }));
    }

    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    let mut clipboard_parts = Vec::new();

    for handle in handles {
        let Ok((img, res)) = handle.await else {
            err_count += 1;
            continue;
        };
        match res {
            Ok(page) => {
                ok_count += 1;
                let fopts = FormatOptions {
                    format: fmt,
                    output_blocks: args.output_blocks,
                    output_lines: args.output_lines,
                    get_coords: args.get_coords,
                    preserve_line_breaks: true,
                    file_label: Some(img.clone()),
                };
                let rendered = formats::format_page(&page, &fopts);
                if multi && fmt == OutputFormat::Text {
                    println!("=== {img} ===\n{rendered}");
                } else {
                    println!("{rendered}");
                }
                if sharex_copy {
                    clipboard_parts.push(
                        page.translation
                            .clone()
                            .unwrap_or_else(|| page.full_text.clone()),
                    );
                }
                if let Some(out_path) = &args.translate_out {
                    let is_svg = out_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("svg"));
                    let write_res = if is_svg {
                        std::fs::write(out_path, overlay::render_overlay_svg(&page, None))
                            .map_err(anyhow::Error::from)
                    } else {
                        std::fs::read(&img)
                            .map_err(anyhow::Error::from)
                            .and_then(|bytes| {
                                overlay::render_overlay_png(
                                    &bytes,
                                    &page,
                                    &overlay::OverlayOptions::default(),
                                )
                            })
                            .and_then(|png| {
                                std::fs::write(out_path, png).map_err(anyhow::Error::from)
                            })
                    };
                    if let Err(err) = write_res {
                        eprintln!(
                            "chrome_lens_ocr: overlay write failed ({}): {err:#}",
                            out_path.display()
                        );
                    }
                }
                if !quiet && fmt == OutputFormat::Text {
                    if let Some(language) = &page.language {
                        eprintln!("[language: {language}]");
                    }
                    eprintln!(
                        "[{} paragraph(s), uploaded at {}x{}]",
                        page.paragraphs.len(),
                        page.image_width,
                        page.image_height
                    );
                }
            }
            Err(err) => {
                err_count += 1;
                if fmt == OutputFormat::Oneline {
                    println!(
                        "{}",
                        formats::format_error_oneline(&img, &format!("{err:#}"))
                    );
                } else {
                    eprintln!("chrome_lens_ocr: {img}: {err:#}");
                }
            }
        }
    }

    if sharex_copy
        && !clipboard_parts.is_empty()
        && let Err(err) = clipboard::copy_text(&clipboard_parts.join("\n"))
    {
        eprintln!("chrome_lens_ocr: clipboard error: {err:#}");
    }

    if err_count == 0 {
        ExitCode::SUCCESS
    } else if ok_count > 0 {
        ExitCode::from(EXIT_PARTIAL)
    } else {
        ExitCode::FAILURE
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::init();

    let cmd = match parse_args() {
        Ok(cmd) => cmd,
        Err(message) => {
            eprintln!("chrome_lens_ocr: {message}\n\n{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    match cmd {
        Command::Help => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Command::Version => {
            println!("chrome_lens_ocr {VERSION}");
            ExitCode::SUCCESS
        }
        Command::Status => cmd_status().await,
        Command::Config { show, path_only } => cmd_config(show, path_only),
        Command::Daemon { action } => cmd_daemon(&action).await,
        Command::Service { action } => cmd_service(&action),
        Command::ShareX { port, mode } => cmd_sharex(port, &mode),
        Command::Serve {
            service,
            auto,
            host,
            port,
            token,
            allowed_origins,
            idle_timeout_secs,
            config_file,
            proxy,
            api_key,
        } => {
            let cli_s = Settings {
                proxy,
                api_key,
                ..Settings::default()
            };
            let settings = match Settings::resolve(&cli_s, config_file.as_deref()) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("chrome_lens_ocr: {err:#}");
                    return ExitCode::FAILURE;
                }
            };
            let (final_port, final_token, managed, idle) = if service {
                match runtime::ensure_service_config(port.or(settings.port)) {
                    Ok(svc) => (
                        svc.port,
                        Some(token.unwrap_or(svc.token)),
                        Some("service".to_owned()),
                        None,
                    ),
                    Err(err) => {
                        eprintln!("chrome_lens_ocr: {err:#}");
                        return ExitCode::FAILURE;
                    }
                }
            } else if auto {
                (
                    port.unwrap_or(0),
                    Some(token.unwrap_or_else(runtime::generate_token)),
                    Some("auto".to_owned()),
                    Some(
                        idle_timeout_secs
                            .or(settings.daemon_idle_timeout)
                            .unwrap_or(runtime::DEFAULT_IDLE_TIMEOUT_SECS),
                    ),
                )
            } else {
                (
                    port.or(settings.port)
                        .unwrap_or(runtime::DEFAULT_SERVICE_PORT),
                    token,
                    None,
                    idle_timeout_secs,
                )
            };

            let server_cfg = ServerConfig {
                host,
                port: final_port,
                token: final_token,
                allowed_origins,
                managed,
                idle_timeout_secs: idle,
                proxy: settings.proxy,
                api_key: settings.api_key,
                version: VERSION.to_owned(),
            };
            match server::run_server(server_cfg).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("chrome_lens_ocr: {err:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Scan(args) => cmd_scan(args).await,
    }
}
