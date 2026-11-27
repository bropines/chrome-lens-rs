//! A small CLI over the library, mostly for eyeballing a response.
//!
//!     chrome_lens_ocr <image> [--lang <ocr-language>] [--to <target>]
//!     chrome_lens_ocr <image> --search [--ask <question>]
//!     ... [--google-cookies <file>] [--google-email <address>]
//!
//! Set `RUST_LOG=debug` to see the request being made.

use std::process::ExitCode;

use chrome_lens_ocr::{GoogleIdentity, LensClient, ScanOptions, SearchRequest, Selection};

const USAGE: &str = "\
usage: chrome_lens_ocr <image> [options]

  --lang <code>   OCR language. Omitted means \"not stated\", which is what
                  Chromium sends when the user has chosen nothing - not \"en\".
  --to <code>     Translate into this language. Without it Lens returns no
                  translation at all, whatever else is set.
  --from <code>   Source language for the translation. Omitted means detect.
  --flatten       Flatten transparency onto white instead of picking white or
                  black by the content's luminance.
  --search        Search the web with the image instead of reading it, and
                  print the results URL. Open it in your own browser: a
                  headless or fresh one gets a reCAPTCHA instead.
  --ask <text>    With --search: ask AI Mode about the image.
  --google-cookies <file>
                  Sign requests in to your Google account, as desktop Chrome
                  does: a cookies.txt or JSON export of google.com cookies,
                  holding SAPISID. If Google refuses, requests go anonymously.
  --google-email <address>
                  The account's e-mail. Looked up from the cookies if omitted.
";

struct Args {
    image: String,
    options: ScanOptions,
    search: bool,
    ask: Option<String>,
    google_cookies: Option<String>,
    google_email: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut image: Option<String> = None;
    let mut options = ScanOptions::default();
    let mut search = false;
    let mut ask = None;
    let mut google_cookies = None;
    let mut google_email = None;
    let mut argv = std::env::args().skip(1);

    while let Some(arg) = argv.next() {
        let mut value = |flag: &str| -> Result<String, String> {
            argv.next().ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--lang" => options.ocr_language = Some(value("--lang")?),
            "--to" => options.target_language = Some(value("--to")?),
            "--from" => options.source_language = Some(value("--from")?),
            "--flatten" => {
                options.alpha_mode = chrome_lens_ocr::image_processor::AlphaMode::Flatten;
            }
            "--search" => search = true,
            "--ask" => ask = Some(value("--ask")?),
            "--google-cookies" => google_cookies = Some(value("--google-cookies")?),
            "--google-email" => google_email = Some(value("--google-email")?),
            "-h" | "--help" => return Err(String::new()),
            other if other.starts_with('-') => return Err(format!("unknown option {other}")),
            other if image.is_none() => image = Some(other.to_owned()),
            other => return Err(format!("unexpected argument {other}")),
        }
    }

    if ask.is_some() && !search {
        return Err("--ask goes with --search".to_owned());
    }
    Ok(Args {
        image: image.ok_or_else(|| "no image given".to_owned())?,
        options,
        search,
        ask,
        google_cookies,
        google_email,
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::init();

    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            if !message.is_empty() {
                eprintln!("chrome_lens_ocr: {message}\n");
            }
            eprint!("{USAGE}");
            // 64 is EX_USAGE: a wrong command line, not a failed scan.
            return ExitCode::from(64);
        }
    };

    let mut client = LensClient::new(None);
    if let Some(path) = &args.google_cookies {
        match GoogleIdentity::from_file(path) {
            Ok(identity) => {
                client = client.with_identity(match &args.google_email {
                    Some(email) => identity.with_email(email),
                    None => identity,
                });
            }
            Err(error) => {
                eprintln!("chrome_lens_ocr: {error:#}");
                return ExitCode::FAILURE;
            }
        }
    }

    if args.search {
        let mut request = SearchRequest::new(Selection::WholeImage);
        if let Some(question) = args.ask {
            request = request.ask(question);
        }
        return match client
            .search_path(&args.image, &args.options, request)
            .await
        {
            Ok(found) => {
                println!("{}", found.url);
                eprintln!(
                    "[{} object(s) detected; the link is good for about half an hour]",
                    found.objects.len()
                );
                if args.google_cookies.is_some() {
                    eprintln!(
                        "[{}]",
                        if found.signed_in {
                            "signed in to your Google account"
                        } else {
                            "Google did not accept the sign-in; searched anonymously"
                        }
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

    let page = match client.scan_path(&args.image, &args.options).await {
        Ok(page) => page,
        Err(error) => {
            eprintln!("chrome_lens_ocr: {error:#}");
            return ExitCode::FAILURE;
        }
    };

    println!("{}", page.full_text);

    if let Some(language) = &page.language {
        eprintln!("\n[language: {language}]");
    }
    eprintln!(
        "[{} paragraph(s), uploaded at {}x{}]",
        page.paragraphs.len(),
        page.image_width,
        page.image_height
    );

    if page.translation.is_some() {
        println!("\n--- translation ---");
        for (index, paragraph) in page.paragraphs.iter().enumerate() {
            let Some(translation) = &paragraph.translation else {
                eprintln!("[paragraph {} came back untranslated]", index + 1);
                continue;
            };
            println!("{}", translation.text);

            // The per-line split is what an overlay actually draws, each piece
            // over the source line it came from, so show it when it is there.
            let per_line: Vec<&str> = paragraph
                .lines
                .iter()
                .filter_map(|line| line.translation.as_deref())
                .collect();
            if per_line.len() > 1 {
                for (line, text) in paragraph.lines.iter().zip(&per_line) {
                    match &line.geometry {
                        Some(g) => eprintln!("    [{:.3},{:.3}] {text}", g.center_x, g.center_y),
                        None => eprintln!("    [no box] {text}"),
                    }
                }
            }
        }
    }

    ExitCode::SUCCESS
}
