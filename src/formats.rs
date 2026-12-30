//! Output formatters for OCR/translation [`Page`] results.
//!
//! Supports plain text, JSON, JSONL, single-line tab-separated output, hOCR,
//! and Tesseract-style TSV.

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::{GeometryData, Line, Page, Paragraph, Word};

/// Supported CLI/server output formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    Text,
    Json,
    Jsonl,
    Oneline,
    Hocr,
    Tsv,
}

impl OutputFormat {
    /// Parses a format name case-insensitively.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "text" | "txt" | "plain" => Some(Self::Text),
            "json" => Some(Self::Json),
            "jsonl" | "ndjson" => Some(Self::Jsonl),
            "oneline" | "one-line" | "one_line" => Some(Self::Oneline),
            "hocr" => Some(Self::Hocr),
            "tsv" => Some(Self::Tsv),
            _ => None,
        }
    }
}

/// Options controlling how a [`Page`] is rendered.
#[derive(Clone, Debug)]
pub struct FormatOptions {
    pub format: OutputFormat,
    pub output_blocks: bool,
    pub output_lines: bool,
    pub get_coords: bool,
    pub preserve_line_breaks: bool,
    pub file_label: Option<String>,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            format: OutputFormat::Text,
            output_blocks: false,
            output_lines: false,
            get_coords: false,
            preserve_line_breaks: true,
            file_label: None,
        }
    }
}

/// Converts a [`Page`] into a JSON value compatible with `chrome-lens-py`'s
/// `/v1/ocr/raw?format=json` response shape.
#[must_use]
pub fn page_to_json(page: &Page, file_label: Option<&str>, include_coords: bool) -> Value {
    let paragraphs: Vec<Value> = page
        .paragraphs
        .iter()
        .map(|p| paragraph_to_json(p, include_coords))
        .collect();

    let mut obj = json!({
        "ocr_text": page.full_text,
        "translated_text": page.translation,
        "detected_language": page.language,
        "image_width": page.image_width,
        "image_height": page.image_height,
        "paragraphs": paragraphs,
    });

    if let (Some(label), Some(map)) = (file_label, obj.as_object_mut()) {
        map.insert("file".to_owned(), Value::String(label.to_owned()));
    }

    obj
}

/// Formats `page` according to `opts`.
#[must_use]
pub fn format_page(page: &Page, opts: &FormatOptions) -> String {
    match opts.format {
        OutputFormat::Text => format_text(page, opts),
        OutputFormat::Json => {
            let value = page_to_json(page, opts.file_label.as_deref(), opts.get_coords);
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned())
        }
        OutputFormat::Jsonl => {
            let value = page_to_json(page, opts.file_label.as_deref(), opts.get_coords);
            serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_owned())
        }
        OutputFormat::Oneline => {
            let text = flatten_oneline(&page.full_text);
            match opts.file_label.as_deref() {
                Some(label) => format!("{}\t{text}", flatten_oneline(label)),
                None => text,
            }
        }
        OutputFormat::Hocr => format_hocr(page, opts.file_label.as_deref()),
        OutputFormat::Tsv => format_tsv(page),
    }
}

/// Formats a per-file failure for `oneline` batch output.
#[must_use]
pub fn format_error_oneline(file_label: &str, error: &str) -> String {
    format!(
        "{}\tERROR: {}",
        flatten_oneline(file_label),
        flatten_oneline(error)
    )
}

fn format_text(page: &Page, opts: &FormatOptions) -> String {
    let raw = if opts.output_lines {
        page.paragraphs
            .iter()
            .flat_map(|p| p.lines.iter().map(|l| l.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n")
    } else if opts.output_blocks {
        page.paragraphs
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        page.full_text.clone()
    };

    if opts.preserve_line_breaks {
        raw
    } else {
        flatten_oneline(&raw)
    }
}

fn paragraph_to_json(paragraph: &Paragraph, include_coords: bool) -> Value {
    let lines: Vec<Value> = paragraph
        .lines
        .iter()
        .map(|l| line_to_json(l, include_coords))
        .collect();

    let mut obj = json!({
        "text": paragraph.text,
        "lines": lines,
    });
    let map = obj.as_object_mut().expect("object literal");

    if let Some(lang) = &paragraph.language {
        map.insert("language".to_owned(), Value::String(lang.clone()));
    }
    if let Some(tr) = &paragraph.translation {
        map.insert(
            "translation".to_owned(),
            json!({
                "text": tr.text,
                "source_language": tr.source_language,
                "target_language": tr.target_language,
            }),
        );
    }
    if include_coords && let Some(geo) = &paragraph.geometry {
        map.insert("geometry".to_owned(), geometry_to_json(geo));
    }

    obj
}

fn line_to_json(line: &Line, include_coords: bool) -> Value {
    let words: Vec<Value> = line
        .words
        .iter()
        .map(|w| word_to_json(w, include_coords))
        .collect();

    let mut obj = json!({
        "text": line.text,
        "words": words,
    });
    let map = obj.as_object_mut().expect("object literal");

    if let Some(tr) = &line.translation {
        map.insert("translation".to_owned(), Value::String(tr.clone()));
    }
    if include_coords && let Some(geo) = &line.geometry {
        map.insert("geometry".to_owned(), geometry_to_json(geo));
    }

    obj
}

fn word_to_json(word: &Word, include_coords: bool) -> Value {
    let mut obj = json!({
        "text": word.text,
        "separator": word.separator,
    });
    if include_coords
        && let Some(geo) = &word.geometry
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("geometry".to_owned(), geometry_to_json(geo));
    }
    obj
}

fn geometry_to_json(geo: &GeometryData) -> Value {
    json!({
        "center_x": geo.center_x,
        "center_y": geo.center_y,
        "width": geo.width,
        "height": geo.height,
        "rotation_z": geo.rotation_z,
        "angle_deg": geo.angle_deg,
    })
}

fn format_hocr(page: &Page, file_label: Option<&str>) -> String {
    let w = page.image_width.max(0);
    let h = page.image_height.max(0);
    let image_attr = file_label
        .map(|label| format!("image \"{}\"; ", escape_html(label)))
        .unwrap_or_default();

    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" ");
    out.push_str("\"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\">\n");
    out.push_str("<html xmlns=\"http://www.w3.org/1999/xhtml\" xml:lang=\"en\" lang=\"en\">\n");
    out.push_str("<head><meta charset=\"utf-8\" /><title>hOCR</title></head>\n<body>\n");
    let _ = writeln!(
        out,
        "<div class=\"ocr_page\" id=\"page_1\" title=\"{image_attr}bbox 0 0 {w} {h}; ppageno 0\">"
    );

    let mut line_id = 0_usize;
    let mut word_id = 0_usize;
    for (p_idx, par) in page.paragraphs.iter().enumerate() {
        let par_bbox = bbox_attr(par.geometry.as_ref(), page.image_width, page.image_height);
        let lang_attr = par
            .language
            .as_deref()
            .or(page.language.as_deref())
            .map(|l| format!(" lang=\"{}\"", escape_html(l)))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  <p class=\"ocr_par\" id=\"par_{}\"{lang_attr} title=\"{par_bbox}\">",
            p_idx + 1
        );

        for line in &par.lines {
            line_id += 1;
            let line_bbox = bbox_attr(line.geometry.as_ref(), page.image_width, page.image_height);
            let _ = writeln!(
                out,
                "    <span class=\"ocr_line\" id=\"line_{line_id}\" title=\"{line_bbox}\">"
            );

            for word in &line.words {
                word_id += 1;
                let word_bbox =
                    bbox_attr(word.geometry.as_ref(), page.image_width, page.image_height);
                let _ = writeln!(
                    out,
                    "      <span class=\"ocrx_word\" id=\"word_{word_id}\" title=\"{word_bbox}\">{}</span>",
                    escape_html(&word.text)
                );
            }

            out.push_str("    </span>\n");
        }

        out.push_str("  </p>\n");
    }

    out.push_str("</div>\n</body>\n</html>\n");
    out
}

fn format_tsv(page: &Page) -> String {
    let mut out = String::from(
        "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n",
    );

    let img_w = page.image_width.max(0);
    let img_h = page.image_height.max(0);
    let _ = writeln!(out, "1\t1\t0\t0\t0\t0\t0\t0\t{img_w}\t{img_h}\t-1\t");

    for (p_idx, par) in page.paragraphs.iter().enumerate() {
        let par_num = p_idx + 1;
        let (pl, pt, pw, ph) =
            rect_pixels(par.geometry.as_ref(), page.image_width, page.image_height);
        let _ = writeln!(
            out,
            "3\t1\t1\t{par_num}\t0\t0\t{pl}\t{pt}\t{pw}\t{ph}\t-1\t"
        );

        for (l_idx, line) in par.lines.iter().enumerate() {
            let line_num = l_idx + 1;
            let (ll, lt, lw, lh) =
                rect_pixels(line.geometry.as_ref(), page.image_width, page.image_height);
            let _ = writeln!(
                out,
                "4\t1\t1\t{par_num}\t{line_num}\t0\t{ll}\t{lt}\t{lw}\t{lh}\t-1\t"
            );

            for (w_idx, word) in line.words.iter().enumerate() {
                let word_num = w_idx + 1;
                let (wl, wt, ww, wh) =
                    rect_pixels(word.geometry.as_ref(), page.image_width, page.image_height);
                let _ = writeln!(
                    out,
                    "5\t1\t1\t{par_num}\t{line_num}\t{word_num}\t{wl}\t{wt}\t{ww}\t{wh}\t-1\t{}",
                    flatten_oneline(&word.text)
                );
            }
        }
    }

    out
}

fn rect_pixels(geo: Option<&GeometryData>, img_w: i32, img_h: i32) -> (i32, i32, i32, i32) {
    let Some(g) = geo else {
        return (0, 0, 0, 0);
    };
    let w_f = img_w.max(0) as f32;
    let h_f = img_h.max(0) as f32;
    let left = ((g.center_x - g.width * 0.5) * w_f).round() as i32;
    let top = ((g.center_y - g.height * 0.5) * h_f).round() as i32;
    let width = (g.width * w_f).round().max(0.0) as i32;
    let height = (g.height * h_f).round().max(0.0) as i32;
    (left.max(0), top.max(0), width, height)
}

fn bbox_attr(geo: Option<&GeometryData>, img_w: i32, img_h: i32) -> String {
    let (left, top, width, height) = rect_pixels(geo, img_w, img_h);
    let right = left.saturating_add(width);
    let bottom = top.saturating_add(height);
    format!("bbox {left} {top} {right} {bottom}")
}

fn flatten_oneline(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CoordinateType, Translation};

    fn sample_page() -> Page {
        let geo = GeometryData {
            center_x: 0.5,
            center_y: 0.5,
            width: 0.4,
            height: 0.2,
            rotation_z: 0.0,
            angle_deg: 0.0,
            coordinate_type: CoordinateType::Normalized,
        };
        Page {
            full_text: "Hello world\nSecond line".to_owned(),
            language: Some("en".to_owned()),
            translation: Some("Привет мир".to_owned()),
            image_width: 1000,
            image_height: 500,
            paragraphs: vec![Paragraph {
                text: "Hello world\nSecond line".to_owned(),
                geometry: Some(geo),
                language: Some("en".to_owned()),
                translation: Some(Translation {
                    text: "Привет мир".to_owned(),
                    source_language: Some("en".to_owned()),
                    target_language: Some("ru".to_owned()),
                }),
                lines: vec![Line {
                    text: "Hello world".to_owned(),
                    geometry: Some(geo),
                    translation: Some("Привет мир".to_owned()),
                    words: vec![
                        Word {
                            text: "Hello".to_owned(),
                            separator: " ".to_owned(),
                            geometry: Some(geo),
                        },
                        Word {
                            text: "world".to_owned(),
                            separator: String::new(),
                            geometry: None,
                        },
                    ],
                }],
            }],
        }
    }

    #[test]
    fn output_format_parse_is_case_insensitive() {
        assert_eq!(OutputFormat::parse("TEXT"), Some(OutputFormat::Text));
        assert_eq!(OutputFormat::parse("json"), Some(OutputFormat::Json));
        assert_eq!(OutputFormat::parse("jsonl"), Some(OutputFormat::Jsonl));
        assert_eq!(OutputFormat::parse("one-line"), Some(OutputFormat::Oneline));
        assert_eq!(OutputFormat::parse("hOCR"), Some(OutputFormat::Hocr));
        assert_eq!(OutputFormat::parse("tsv"), Some(OutputFormat::Tsv));
        assert_eq!(OutputFormat::parse("unknown"), None);
    }

    #[test]
    fn json_and_jsonl_include_expected_fields() {
        let page = sample_page();
        let value = page_to_json(&page, Some("shot.png"), true);
        assert_eq!(value["ocr_text"], "Hello world\nSecond line");
        assert_eq!(value["translated_text"], "Привет мир");
        assert_eq!(value["detected_language"], "en");
        assert_eq!(value["image_width"], 1000);
        assert_eq!(value["image_height"], 500);
        assert_eq!(value["file"], "shot.png");
        assert!(value["paragraphs"][0]["geometry"].is_object());

        let jsonl = format_page(
            &page,
            &FormatOptions {
                format: OutputFormat::Jsonl,
                ..FormatOptions::default()
            },
        );
        assert!(!jsonl.contains('\n'));
    }

    #[test]
    fn oneline_and_error_oneline_flatten_whitespace() {
        let page = sample_page();
        let line = format_page(
            &page,
            &FormatOptions {
                format: OutputFormat::Oneline,
                file_label: Some("img.png".to_owned()),
                ..FormatOptions::default()
            },
        );
        assert_eq!(line, "img.png\tHello world Second line");
        assert_eq!(
            format_error_oneline("img.png", "bad\nerror\there"),
            "img.png\tERROR: bad error here"
        );
    }

    #[test]
    fn hocr_and_tsv_render_boxes_and_words() {
        let page = sample_page();
        let hocr = format_page(
            &page,
            &FormatOptions {
                format: OutputFormat::Hocr,
                file_label: Some("a<b>.png".to_owned()),
                ..FormatOptions::default()
            },
        );
        assert!(hocr.contains("ocr_page"));
        assert!(hocr.contains("a&lt;b&gt;.png"));
        assert!(hocr.contains("bbox 300 200 700 300"));
        assert!(hocr.contains("Hello"));

        let tsv = format_page(
            &page,
            &FormatOptions {
                format: OutputFormat::Tsv,
                ..FormatOptions::default()
            },
        );
        assert!(tsv.starts_with("level\tpage_num\tblock_num"));
        assert!(tsv.contains("5\t1\t1\t1\t1\t1\t300\t200\t400\t100\t-1\tHello"));
    }
}
