//! Minimal optional overlay renderer for OCR/translation results.
//!
//! Provides in-place text erasing on raster images ([`erase_regions`],
//! [`render_overlay_png`]) and self-contained SVG overlays
//! ([`render_overlay_svg`]) using only the existing `image` crate.

use std::fmt::Write as _;
use std::io::Cursor;

use anyhow::{Context, Result};
use chrome_lens_ocr::{GeometryData, Page};
use image::{ImageFormat, Rgba, RgbaImage};

/// Solid semi-opaque white backing used by [`EraseMode::BoxFill`].
const BOX_FILL_COLOR: Rgba<u8> = Rgba([255, 255, 255, 230]);
/// Fallback color when a region has no usable perimeter pixels.
const FALLBACK_BG_COLOR: Rgba<u8> = Rgba([255, 255, 255, 255]);
/// Default SVG canvas size when [`Page`] dimensions are missing or non-positive.
const DEFAULT_SVG_DIMENSION: f32 = 1000.0;

/// How detected text boxes are erased from the source image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EraseMode {
    /// Fill each box with the median color sampled from its perimeter.
    #[default]
    Patch,
    /// Fill each box with a solid semi-opaque white contrast backing.
    BoxFill,
}

/// Options controlling raster overlay erasing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayOptions {
    /// Erase strategy applied to each detected text line box.
    pub erase_mode: EraseMode,
    /// Extra pixels added to every side of a clamped line bounding box.
    pub pad_px: u32,
}

impl Default for OverlayOptions {
    fn default() -> Self {
        Self {
            erase_mode: EraseMode::Patch,
            pad_px: 2,
        }
    }
}

/// Samples perimeter pixels just outside `[x0..x1, y0..y1]` and returns their
/// per-channel median RGBA color.
///
/// Falls back to opaque white when the image is empty or no perimeter pixels
/// exist inside the image bounds.
pub fn sample_background_color(img: &RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32) -> Rgba<u8> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || x0 >= x1 || y0 >= y1 {
        return FALLBACK_BG_COLOR;
    }

    let rx0 = x0.min(w);
    let ry0 = y0.min(h);
    let rx1 = x1.min(w);
    let ry1 = y1.min(h);

    let mut rs = Vec::new();
    let mut gs = Vec::new();
    let mut bs = Vec::new();
    let mut as_ = Vec::new();

    let mut push = |x: u32, y: u32| {
        let Rgba([r, g, b, a]) = *img.get_pixel(x, y);
        rs.push(r);
        gs.push(g);
        bs.push(b);
        as_.push(a);
    };

    let sx0 = rx0.saturating_sub(1);
    let sx1 = rx1.saturating_add(1).min(w);

    // Top row immediately above the box.
    if ry0 > 0 {
        let y = ry0 - 1;
        for x in sx0..sx1 {
            push(x, y);
        }
    }

    // Bottom row immediately below the box.
    if ry1 < h {
        let y = ry1;
        for x in sx0..sx1 {
            push(x, y);
        }
    }

    // Left and right columns beside the box.
    for y in ry0..ry1 {
        if rx0 > 0 {
            push(rx0 - 1, y);
        }
        if rx1 < w {
            push(rx1, y);
        }
    }

    // If the box covers the entire image, fall back to its inner edge.
    if ry0 == 0 && ry1 == h && rx0 == 0 && rx1 == w {
        let top = ry0;
        let bottom = ry1.saturating_sub(1);
        let left = rx0;
        let right = rx1.saturating_sub(1);
        for x in rx0..rx1 {
            push(x, top);
            if bottom != top {
                push(x, bottom);
            }
        }
        for y in ry0.saturating_add(1)..bottom {
            push(left, y);
            if right != left {
                push(right, y);
            }
        }
    }

    if rs.is_empty() {
        return FALLBACK_BG_COLOR;
    }

    Rgba([
        median_channel(&mut rs),
        median_channel(&mut gs),
        median_channel(&mut bs),
        median_channel(&mut as_),
    ])
}

/// Erases every line with geometry in `page` inside `img`.
pub fn erase_regions(img: &mut RgbaImage, page: &Page, opts: &OverlayOptions) {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return;
    }

    for paragraph in &page.paragraphs {
        for line in &paragraph.lines {
            let Some(geo) = line.geometry else {
                continue;
            };
            let Some((x0, y0, x1, y1)) = geometry_to_pixel_bounds(&geo, w, h, opts.pad_px) else {
                continue;
            };

            let fill = match opts.erase_mode {
                EraseMode::Patch => sample_background_color(img, x0, y0, x1, y1),
                EraseMode::BoxFill => BOX_FILL_COLOR,
            };

            for y in y0..y1 {
                for x in x0..x1 {
                    img.put_pixel(x, y, fill);
                }
            }
        }
    }
}

/// Decodes `image_bytes`, erases every detected text line region, and encodes
/// the result as PNG bytes in memory.
pub fn render_overlay_png(
    image_bytes: &[u8],
    page: &Page,
    opts: &OverlayOptions,
) -> Result<Vec<u8>> {
    let mut img = image::load_from_memory(image_bytes)
        .context("failed to decode input image")?
        .to_rgba8();
    erase_regions(&mut img, page, opts);

    let mut cursor = Cursor::new(Vec::new());
    img.write_to(&mut cursor, ImageFormat::Png)
        .context("failed to encode overlay PNG")?;
    Ok(cursor.into_inner())
}

/// Renders a self-contained SVG overlay placing each line's translation (or
/// source text) at its normalized [`GeometryData`] position and rotation.
pub fn render_overlay_svg(page: &Page, image_data_url: Option<&str>) -> String {
    let width = if page.image_width > 0 {
        page.image_width as f32
    } else {
        DEFAULT_SVG_DIMENSION
    };
    let height = if page.image_height > 0 {
        page.image_height as f32
    } else {
        DEFAULT_SVG_DIMENSION
    };

    let mut out = String::new();
    let _ = writeln!(out, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    let _ = writeln!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" \
         viewBox=\"0 0 {width:.0} {height:.0}\" \
         width=\"{width:.0}\" height=\"{height:.0}\">"
    );

    if let Some(url) = image_data_url {
        let escaped_url = xml_escape(url);
        let _ = writeln!(
            out,
            "  <image href=\"{escaped_url}\" x=\"0\" y=\"0\" \
             width=\"{width:.0}\" height=\"{height:.0}\" />"
        );
    }

    for paragraph in &page.paragraphs {
        for line in &paragraph.lines {
            let Some(geo) = line.geometry else {
                continue;
            };
            if !geo.center_x.is_finite()
                || !geo.center_y.is_finite()
                || !geo.width.is_finite()
                || !geo.height.is_finite()
            {
                continue;
            }

            let label = line
                .translation
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| line.text.trim());
            if label.is_empty() {
                continue;
            }

            let cx = geo.center_x * width;
            let cy = geo.center_y * height;
            let bw = (geo.width * width).max(1.0);
            let bh = (geo.height * height).max(1.0);
            let x = cx - bw * 0.5;
            let y = cy - bh * 0.5;
            let font_size = (bh * 0.72).clamp(8.0, 256.0);
            let escaped = xml_escape(label);

            if geo.angle_deg.is_finite() && geo.angle_deg.abs() > 0.01 {
                let _ = writeln!(
                    out,
                    "  <g transform=\"rotate({:.3} {cx:.2} {cy:.2})\">",
                    geo.angle_deg
                );
            } else {
                let _ = writeln!(out, "  <g>");
            }

            let _ = writeln!(
                out,
                "    <rect x=\"{x:.2}\" y=\"{y:.2}\" width=\"{bw:.2}\" height=\"{bh:.2}\" \
                 rx=\"2\" fill=\"rgba(255,255,255,0.88)\" />"
            );
            let _ = writeln!(
                out,
                "    <text x=\"{cx:.2}\" y=\"{cy:.2}\" font-family=\"sans-serif\" \
                 font-size=\"{font_size:.2}\" fill=\"#111111\" text-anchor=\"middle\" \
                 dominant-baseline=\"central\">{escaped}</text>"
            );
            let _ = writeln!(out, "  </g>");
        }
    }

    let _ = writeln!(out, "</svg>");
    out
}

fn median_channel(values: &mut [u8]) -> u8 {
    let mid = values.len() / 2;
    let (_, median, _) = values.select_nth_unstable(mid);
    *median
}

fn geometry_to_pixel_bounds(
    geo: &GeometryData,
    img_w: u32,
    img_h: u32,
    pad_px: u32,
) -> Option<(u32, u32, u32, u32)> {
    if !geo.center_x.is_finite()
        || !geo.center_y.is_finite()
        || !geo.width.is_finite()
        || !geo.height.is_finite()
        || geo.width <= 0.0
        || geo.height <= 0.0
    {
        return None;
    }

    let wf = img_w as f32;
    let hf = img_h as f32;

    let left = (geo.center_x - geo.width * 0.5) * wf;
    let right = (geo.center_x + geo.width * 0.5) * wf;
    let top = (geo.center_y - geo.height * 0.5) * hf;
    let bottom = (geo.center_y + geo.height * 0.5) * hf;

    let x0 = (left.floor().clamp(0.0, wf) as u32).saturating_sub(pad_px);
    let y0 = (top.floor().clamp(0.0, hf) as u32).saturating_sub(pad_px);
    let x1 = (right.ceil().clamp(0.0, wf) as u32)
        .saturating_add(pad_px)
        .min(img_w);
    let y1 = (bottom.ceil().clamp(0.0, hf) as u32)
        .saturating_add(pad_px)
        .min(img_h);

    if x0 >= x1 || y0 >= y1 {
        return None;
    }

    Some((x0, y0, x1, y1))
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrome_lens_ocr::{CoordinateType, Line, Paragraph};

    fn sample_page(angle_deg: f32, text: &str, translation: Option<&str>) -> Page {
        let geo = GeometryData {
            center_x: 0.5,
            center_y: 0.5,
            width: 0.4,
            height: 0.2,
            rotation_z: angle_deg.to_radians(),
            angle_deg,
            coordinate_type: CoordinateType::Normalized,
        };
        Page {
            full_text: text.to_owned(),
            paragraphs: vec![Paragraph {
                text: text.to_owned(),
                lines: vec![Line {
                    text: text.to_owned(),
                    words: Vec::new(),
                    geometry: Some(geo),
                    translation: translation.map(ToOwned::to_owned),
                }],
                geometry: Some(geo),
                language: None,
                translation: None,
            }],
            language: None,
            translation: translation.map(ToOwned::to_owned),
            image_width: 100,
            image_height: 100,
        }
    }

    #[test]
    fn sample_background_color_uses_perimeter_median() {
        let bg = Rgba([20, 140, 220, 255]);
        let mut img = RgbaImage::from_pixel(20, 20, bg);
        // Dark text pixels inside the box.
        for y in 6..14 {
            for x in 6..14 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 255]));
            }
        }
        // Single outlier pixel on the perimeter should not skew the median.
        img.put_pixel(5, 5, Rgba([255, 0, 0, 255]));

        assert_eq!(sample_background_color(&img, 6, 6, 14, 14), bg);
    }

    #[test]
    fn erase_regions_modifies_box_and_preserves_distant_pixels() {
        let bg = Rgba([240, 235, 225, 255]);
        let mut img = RgbaImage::from_pixel(100, 100, bg);
        let text_pixel = Rgba([10, 10, 10, 255]);
        img.put_pixel(50, 50, text_pixel);
        let distant = Rgba([12, 34, 56, 255]);
        img.put_pixel(2, 2, distant);

        let page = sample_page(0.0, "hello", Some("привет"));
        let opts = OverlayOptions {
            erase_mode: EraseMode::Patch,
            pad_px: 2,
        };
        erase_regions(&mut img, &page, &opts);

        assert_eq!(*img.get_pixel(50, 50), bg);
        assert_eq!(*img.get_pixel(2, 2), distant);

        let mut img_fill = RgbaImage::from_pixel(100, 100, bg);
        img_fill.put_pixel(2, 2, distant);
        let fill_opts = OverlayOptions {
            erase_mode: EraseMode::BoxFill,
            pad_px: 0,
        };
        erase_regions(&mut img_fill, &page, &fill_opts);

        assert_eq!(*img_fill.get_pixel(50, 50), BOX_FILL_COLOR);
        assert_eq!(*img_fill.get_pixel(2, 2), distant);
    }

    #[test]
    fn render_overlay_png_returns_valid_png() {
        let img = RgbaImage::from_pixel(64, 48, Rgba([255, 255, 255, 255]));
        let mut encoded = Cursor::new(Vec::new());
        img.write_to(&mut encoded, ImageFormat::Png).unwrap();

        let page = sample_page(0.0, "test", None);
        let out = render_overlay_png(encoded.get_ref(), &page, &OverlayOptions::default()).unwrap();

        assert!(out.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&out).unwrap();
        assert_eq!(decoded.width(), 64);
        assert_eq!(decoded.height(), 48);
    }

    #[test]
    fn render_overlay_svg_escapes_xml_and_includes_translation_and_rotation() {
        let page = sample_page(15.5, "src", Some("A < B & \"C\" 'D'"));
        let svg = render_overlay_svg(&page, Some("data:image/png;base64,AAA&BBB"));

        assert!(svg.contains("<svg xmlns=\"http://www.w3.org/2000/svg\""));
        assert!(svg.contains("href=\"data:image/png;base64,AAA&amp;BBB\""));
        assert!(svg.contains("transform=\"rotate(15.500 50.00 50.00)\""));
        assert!(svg.contains("A &lt; B &amp; &quot;C&quot; &apos;D&apos;"));
        assert!(!svg.contains(">src<"));
    }
}
