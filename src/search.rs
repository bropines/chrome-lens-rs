//! Search the web with an image: the half of Lens that is not in the protobuf.
//!
//! Visual matches, products and the AI Mode answer exist only as Google's
//! results page. Chrome uploads the picture, then opens that page with two ids
//! that name the upload: `vsrid` (a serialized request id) and `gsessionid`
//! (the search session). Google joins them server side and does not care which
//! client made the upload - verified by uploading from a script through a proxy
//! and opening the URL in an unrelated browser. So the job is: open a session,
//! upload, describe the selection, mint the URL.
//!
//! The page has to open in the user's own browser. A headless browser, a fresh
//! profile or an embedded web view gets Google's "unusual traffic" reCAPTCHA
//! instead of results, so this module builds URLs and never fetches them.
//!
//! Like the rest of the crate it does no I/O. The flow, for a caller with its
//! own HTTP client:
//!
//! ```no_run
//! # fn post(url: &str, body: &[u8]) -> Vec<u8> { unimplemented!() }
//! # fn demo(image: chrome_lens_ocr::image_processor::ProcessedImage) -> anyhow::Result<()> {
//! use chrome_lens_ocr::{ScanOptions, LENS_CLUSTER_INFO_ENDPOINT};
//! use chrome_lens_ocr::search::{self, SearchRequest, SearchSession, Selection};
//!
//! let options = ScanOptions::default();
//! // 1. Open a session.
//! let reply = post(LENS_CLUSTER_INFO_ENDPOINT, &search::cluster_info_request_body()?);
//! let mut session = SearchSession::from_cluster_info(&reply)?;
//! // 2. Upload the picture into it.
//! let reply = post(&session.crupload_url(), &session.objects_request_body(&image, &options)?);
//! let objects = search::detected_objects(&reply, image.width, image.height)?;
//! // 3. Describe the selection; the URL names this exact request.
//! let pending = session.interaction(&image, &options, &SearchRequest::new(Selection::WholeImage))?;
//! let reply = post(&session.crupload_url(), &pending.body);
//! search::check_interaction_reply(&reply)?;
//! // 4. Open `pending.url` in the user's browser.
//! # Ok(()) }
//! ```
//!
//! Every POST carries [`crate::request_headers`]. The flow is Chromium's
//! (LensOverlayQueryController, LensOverlayRequestIdGenerator,
//! lens_overlay_url_builder.cc), checked live in chrome-lens-userscript first;
//! chrome-lens-py implements the same one.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use image::DynamicImage;
use prost::Message;

use crate::constants::LENS_CRUPLOAD_ENDPOINT;
use crate::identity::LENS_SIGNED_CRUPLOAD_ENDPOINT;
use crate::image_processor::{AlphaMode, ProcessedImage, encode_for_api};
use crate::proto::lens_overlay_interaction_request_metadata::{
    QueryMetadata, SelectionMetadata, Type as InteractionType, selection_metadata,
};
use crate::proto::*;
use crate::{GeometryData, ScanOptions, Uploaded, client_context, geometry_of, image_data};

/// The results page every search URL points at.
pub const RESULTS_URL: &str = "https://www.google.com/search";

/// Chromium's `cluster-info-lifetime-seconds`; past it the ids stop resolving.
pub const SESSION_LIFETIME: Duration = Duration::from_secs(1800);
/// So a URL is never minted from a session about to expire.
const SESSION_MARGIN: Duration = Duration::from_secs(60);

const WHOLE: [f32; 4] = [0.5, 0.5, 1.0, 1.0];

/// Which tab of the results page to open.
///
/// There is no shopping mode. Chrome's `udm=28` is a tab reached from inside
/// the visual results; asked for directly with a fresh `vsrid` it opens an
/// empty Google Shopping page that never sees the picture (tried, 2026-11-23).
/// Products are one tap away on the visual page instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchMode {
    /// Lens results: visual matches, exact matches, an AI overview.
    #[default]
    Visual,
    /// AI Mode, with the picture attached and the query as the question.
    Ai,
}

/// What to search for inside an uploaded picture.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Selection {
    /// The whole picture.
    #[default]
    WholeImage,
    /// `region` is `[center_x, center_y, width, height]`, normalized 0..1.
    /// `crop` is the JPEG of those pixels, at their own resolution -
    /// [`crop_jpeg`] makes it from the original image. Without it the upload
    /// itself goes as the crop, which works but reads smaller detail worse.
    Region {
        region: [f32; 4],
        crop: Option<Vec<u8>>,
    },
    /// One of the objects Lens detected, by id - as tapping a dot in Chrome.
    Object(String),
}

/// One search to make on an uploaded picture.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchRequest {
    pub selection: Selection,
    pub mode: SearchMode,
    /// Words to add to the picture; for [`SearchMode::Ai`], the question.
    pub query: Option<String>,
    /// `hl`: the language of the results page.
    pub ui_language: Option<String>,
    /// `cs`: dark mode on the results page.
    pub dark: Option<bool>,
}

impl SearchRequest {
    #[must_use]
    pub fn new(selection: Selection) -> Self {
        Self {
            selection,
            ..Default::default()
        }
    }

    /// Ask AI Mode `question` about the selection.
    #[must_use]
    pub fn ask(mut self, question: impl Into<String>) -> Self {
        self.mode = SearchMode::Ai;
        self.query = Some(question.into());
        self
    }

    /// Add words to the picture on a visual search.
    #[must_use]
    pub fn with_words(mut self, words: impl Into<String>) -> Self {
        self.query = Some(words.into());
        self
    }
}

/// A thing Lens found in the picture: what Chrome draws as a tappable dot.
#[derive(Clone, Debug, PartialEq)]
pub struct DetectedObject {
    pub id: String,
    /// Normalized to the picture, like every other box in this crate.
    pub geometry: Option<GeometryData>,
}

/// What a whole search came back with.
#[derive(Clone, Debug)]
pub struct ImageSearch {
    /// The results page, to open in the user's own browser.
    pub url: String,
    /// The session the URL belongs to; it lives about half an hour.
    pub search_session_id: String,
    /// What Lens detected in the picture - ids to search one thing alone.
    pub objects: Vec<DetectedObject>,
    /// Whether the search ran signed in to a Google account. False without a
    /// [`crate::identity::GoogleIdentity`], or when Google refused it.
    pub signed_in: bool,
}

/// The body to send for one search, and the URL that names it.
#[derive(Clone, Debug)]
pub struct PendingSearch {
    /// POST to [`SearchSession::crupload_url`].
    pub body: Vec<u8>,
    /// The results page. Chrome builds it as soon as the request is *sent*,
    /// but the page resolves `vsrid` against that request: open it after the
    /// reply has come back, or it races the request it names.
    pub url: String,
}

/// One search session: the ids `gsessionid` handed out, and the sequence of
/// request ids within it.
#[derive(Clone, Debug)]
pub struct SearchSession {
    server_session_id: String,
    search_session_id: String,
    routing_info: Option<LensOverlayRoutingInfo>,
    uuid: u64,
    context_id: i64,
    sequence: i32,
    opened_at: Instant,
    signed: bool,
}

/// The request that opens a search session. It carries no image.
pub fn cluster_info_request_body() -> Result<Vec<u8>> {
    let request = LensOverlayServerClusterInfoRequest {
        enable_search_session_id: true,
        surface: Surface::Chromium as i32,
        platform: Platform::Web as i32,
        rendering_context: Some(RenderingContext {
            rendering_environment: LensRenderingEnvironment::RenderingEnvLensOverlay as i32,
        }),
    };
    let mut body = Vec::new();
    request
        .encode(&mut body)
        .context("encoding the session request")?;
    Ok(body)
}

impl SearchSession {
    /// Read the reply to [`cluster_info_request_body`].
    pub fn from_cluster_info(body: &[u8]) -> Result<Self> {
        let reply = LensOverlayServerClusterInfoResponse::decode(body)
            .context("decoding the search session reply")?;
        if reply.server_session_id.is_empty() || reply.search_session_id.is_empty() {
            bail!("Lens did not open a search session");
        }
        Ok(Self {
            server_session_id: reply.server_session_id,
            search_session_id: reply.search_session_id,
            routing_info: reply.routing_info,
            uuid: rand::random::<u64>() >> 1,
            context_id: (rand::random::<u64>() >> 1) as i64,
            sequence: 0,
            opened_at: Instant::now(),
            signed: false,
        })
    }

    /// Mark the session as opened on the signed-in host, which is then where
    /// [`Self::crupload_url`] points: its ids are only good on the host that
    /// issued them. See [`crate::identity`].
    #[must_use]
    pub fn on_signed_host(mut self) -> Self {
        self.signed = true;
        self
    }

    /// Whether the session lives on the signed-in host.
    #[must_use]
    pub fn is_signed(&self) -> bool {
        self.signed
    }

    /// The *search* session id, the one the results URL carries.
    #[must_use]
    pub fn search_session_id(&self) -> &str {
        &self.search_session_id
    }

    /// Where this session's uploads and interactions go: crupload, with the
    /// *server* session id so they land on the backend that opened it.
    #[must_use]
    pub fn crupload_url(&self) -> String {
        let endpoint = if self.signed {
            LENS_SIGNED_CRUPLOAD_ENDPOINT
        } else {
            LENS_CRUPLOAD_ENDPOINT
        };
        format!(
            "{endpoint}?gsessionid={}",
            form_encode(&self.server_session_id)
        )
    }

    /// Whether the ids are still good. A stale session has to be reopened and
    /// the picture uploaded again; Chrome does the same.
    #[must_use]
    pub fn is_fresh(&self) -> bool {
        self.opened_at.elapsed() < SESSION_LIFETIME - SESSION_MARGIN
    }

    fn next_id(&mut self, analytics_id: [u8; 16]) -> LensOverlayRequestId {
        self.sequence += 1;
        LensOverlayRequestId {
            uuid: Some(self.uuid),
            sequence_id: Some(self.sequence),
            image_sequence_id: Some(1),
            analytics_id: Some(analytics_id.to_vec()),
            // The initial request bumps long_context_id to 1 and nothing
            // after it does.
            long_context_id: Some(1),
            routing_info: self.routing_info.clone(),
            time_usec: Some(now_usec()),
            context_id: Some(self.context_id),
            ..Default::default()
        }
    }

    /// The upload: the picture, as the first request of the session.
    ///
    /// Its reply is an ordinary objects response - [`crate::parse_response_bytes`]
    /// reads the text from it and [`detected_objects`] the things to tap.
    pub fn objects_request_body(
        &mut self,
        image: &ProcessedImage,
        options: &ScanOptions,
    ) -> Result<Vec<u8>> {
        let request_id = self.next_id(rand::random());
        let request = LensOverlayServerRequest {
            objects_request: Some(LensOverlayObjectsRequest {
                request_context: Some(LensOverlayRequestContext {
                    request_id: Some(request_id),
                    client_context: Some(client_context(options, false)),
                }),
                image_data: Some(image_data(image)),
                ..Default::default()
            }),
            ..Default::default()
        };
        encode(&request)
    }

    /// One search on the uploaded picture: the request body, and the URL that
    /// will name it once the request has been answered.
    pub fn interaction(
        &mut self,
        image: &ProcessedImage,
        options: &ScanOptions,
        search: &SearchRequest,
    ) -> Result<PendingSearch> {
        let words = search.query.as_deref().map(str::trim).unwrap_or_default();
        let analytics_id: [u8; 16] = rand::random();
        let request_id = self.next_id(analytics_id);

        let (kind, selection, crop) = match &search.selection {
            Selection::Object(id) => (
                InteractionType::Tap,
                selection_metadata::Selection::Object(selection_metadata::Object {
                    object_id: id.clone(),
                    geometry: None,
                }),
                None,
            ),
            whole_or_region => {
                let (region, pixels) = match whole_or_region {
                    Selection::Region { region, crop } => (clamp_region(*region), crop.clone()),
                    _ => (WHOLE, None),
                };
                // The selected pixels, as Chrome sends them: the crop at its
                // own resolution when there is one, the upload otherwise.
                let image_crop = ImageCrop {
                    image: Some(ClientImage {
                        image_content: pixels.unwrap_or_else(|| image.bytes.clone()),
                    }),
                    zoomed_crop: Some(ZoomedCrop {
                        crop: Some(normalized_box(region)),
                        parent_width: Some(image.width),
                        parent_height: Some(image.height),
                        zoom: Some(1.0),
                    }),
                    ..Default::default()
                };
                (
                    InteractionType::RegionSearch,
                    selection_metadata::Selection::Region(selection_metadata::Region {
                        region: Some(normalized_box(region)),
                    }),
                    Some(image_crop),
                )
            }
        };

        let metadata = LensOverlayInteractionRequestMetadata {
            r#type: kind as i32,
            selection_metadata: Some(SelectionMetadata {
                selection: Some(selection),
            }),
            query_metadata: (!words.is_empty()).then(|| QueryMetadata {
                text_query: Some(TextQuery {
                    query: Some(words.to_owned()),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        };

        let request = LensOverlayServerRequest {
            interaction_request: Some(LensOverlayInteractionRequest {
                request_context: Some(LensOverlayRequestContext {
                    request_id: Some(request_id),
                    client_context: Some(client_context(options, false)),
                }),
                interaction_request_metadata: Some(metadata),
                image_crop: crop,
            }),
            ..Default::default()
        };
        let body = encode(&request)?;

        // RequestIdUpdateMode::kSearchUrl: one more sequence step, the same
        // analytics id as the interaction it names.
        let url_id = self.next_id(analytics_id);
        let vsrid = base64url(&url_id.encode_to_vec());
        let url = build_search_url(
            &self.search_session_id,
            &vsrid,
            search.mode,
            words,
            search.ui_language.as_deref(),
            search.dark,
        );
        Ok(PendingSearch { body, url })
    }
}

/// What Lens detected in the picture, from the upload's reply.
pub fn detected_objects(body: &[u8], width: i32, height: i32) -> Result<Vec<DetectedObject>> {
    let reply = LensOverlayServerResponse::decode(body).context("decoding Lens's reply")?;
    let uploaded = Uploaded {
        width: width as f32,
        height: height as f32,
    };
    Ok(reply
        .objects_response
        .map(|objects| objects.overlay_objects)
        .unwrap_or_default()
        .into_iter()
        .filter(|object| !object.id.is_empty())
        .map(|object| DetectedObject {
            geometry: object
                .geometry
                .as_ref()
                .and_then(|g| geometry_of(g, uploaded)),
            id: object.id,
        })
        .collect())
}

/// Check the reply to an interaction. Only a non-zero `error_type` is an
/// error; a reply is otherwise small and carries nothing a caller needs.
pub fn check_interaction_reply(body: &[u8]) -> Result<()> {
    let reply = LensOverlayServerResponse::decode(body).context("decoding Lens's reply")?;
    match reply.error {
        Some(error) if error.error_type != 0 => Err(anyhow!(
            "Lens returned server error type {}",
            error.error_type
        )),
        _ => Ok(()),
    }
}

/// The JPEG of `region` of `original`, for [`Selection::Region`].
///
/// Cut from the original rather than the downscaled upload, so a small
/// region arrives at far higher effective resolution than it has inside the
/// whole picture - the same reason chrome-lens-py's region OCR does it.
pub fn crop_jpeg(original: &DynamicImage, region: [f32; 4]) -> Result<Vec<u8>> {
    let [cx, cy, w, h] = clamp_region(region);
    let (width, height) = (original.width() as f32, original.height() as f32);
    let left = ((cx - w / 2.0) * width).round().max(0.0) as u32;
    let top = ((cy - h / 2.0) * height).round().max(0.0) as u32;
    let right = (((cx + w / 2.0) * width).round() as u32).min(original.width());
    let bottom = (((cy + h / 2.0) * height).round() as u32).min(original.height());
    if right <= left || bottom <= top {
        bail!("region {region:?} is empty in a {width}x{height} image");
    }
    let cropped = original.crop_imm(left, top, right - left, bottom - top);
    Ok(encode_for_api(&cropped, AlphaMode::Contrast)?.bytes)
}

/// Clamp a box to the picture, so a drag past the edge still means something.
#[must_use]
pub fn clamp_region(region: [f32; 4]) -> [f32; 4] {
    let [cx, cy, w, h] = region;
    let (x0, y0) = ((cx - w / 2.0).max(0.0), (cy - h / 2.0).max(0.0));
    let (x1, y1) = ((cx + w / 2.0).min(1.0), (cy + h / 2.0).min(1.0));
    [
        (x0 + x1) / 2.0,
        (y0 + y1) / 2.0,
        (x1 - x0).max(0.0),
        (y1 - y0).max(0.0),
    ]
}

/// The results URL, as Chromium's `BuildLensSearchURL` builds it.
///
/// `gsessionid` is the *search* session id; the server one only ever goes on
/// crupload. The logging parameters (vsint, plla, qsubts, cud) are left out:
/// the page renders without them.
#[must_use]
pub fn build_search_url(
    search_session_id: &str,
    vsrid: &str,
    mode: SearchMode,
    query: &str,
    ui_language: Option<&str>,
    dark: Option<bool>,
) -> String {
    let words = query.trim();
    let multimodal = !words.is_empty() || mode == SearchMode::Ai;
    let udm = match mode {
        SearchMode::Ai => "50",
        SearchMode::Visual if multimodal => "24",
        SearchMode::Visual => "26",
    };
    let mut params = vec![
        ("q", words),
        ("lns_mode", if multimodal { "mu" } else { "un" }),
        ("lns_fp", "1"),
        ("lns_surface", "42"),
        ("gsessionid", search_session_id),
        ("udm", udm),
        ("vsrid", vsrid),
        ("source", "chrome.cr.ctxi"),
    ];
    url_with(&mut params, ui_language, dark)
}

/// A plain text search, as Chrome sends one for selected words.
///
/// Chromium's `BuildTextOnlySearchURL`: no upload and no session - the words
/// are the query, and the lns_* parameters only say where it came from.
#[must_use]
pub fn text_search_url(words: &str, ui_language: Option<&str>, dark: Option<bool>) -> String {
    let mut params = vec![
        ("q", words.trim()),
        ("lns_fp", "1"),
        ("lns_mode", "text"),
        ("lns_surface", "42"),
    ];
    url_with(&mut params, ui_language, dark)
}

fn url_with<'a>(
    params: &mut Vec<(&'static str, &'a str)>,
    ui_language: Option<&'a str>,
    dark: Option<bool>,
) -> String {
    if let Some(language) = ui_language {
        params.push(("hl", language));
    }
    if let Some(dark) = dark {
        params.push(("cs", if dark { "1" } else { "0" }));
    }
    let query = params
        .iter()
        .map(|(key, value)| format!("{key}={}", form_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{RESULTS_URL}?{query}")
}

/// `application/x-www-form-urlencoded`, as Python's `quote_plus` writes it, so
/// the URLs here are byte for byte the ones chrome-lens-py builds.
fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// base64url without padding, which is how Chromium writes `vsrid`.
#[must_use]
pub fn base64url(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        let symbols = chunk.len() + 1;
        for i in 0..symbols {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn normalized_box(region: [f32; 4]) -> CenterRotatedBox {
    let [cx, cy, w, h] = region;
    CenterRotatedBox {
        center_x: Some(cx),
        center_y: Some(cy),
        width: Some(w),
        height: Some(h),
        coordinate_type: Some(CoordinateType::Normalized as i32),
        ..Default::default()
    }
}

fn encode(request: &LensOverlayServerRequest) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    request.encode(&mut body).context("encoding the request")?;
    Ok(body)
}

fn now_usec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_processor::ProcessedImage;

    fn image() -> ProcessedImage {
        ProcessedImage {
            bytes: b"JPEG".to_vec(),
            width: 800,
            height: 600,
        }
    }

    fn session() -> SearchSession {
        let reply = LensOverlayServerClusterInfoResponse {
            server_session_id: "SRV/1".to_owned(),
            search_session_id: "SRCH".to_owned(),
            routing_info: Some(LensOverlayRoutingInfo {
                server_address: Some("route-1".to_owned()),
                ..Default::default()
            }),
        };
        SearchSession::from_cluster_info(&reply.encode_to_vec()).unwrap()
    }

    fn base64url_decode(text: &str) -> Vec<u8> {
        let value = |c: u8| match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => panic!("not base64url: {c}"),
        };
        let mut bits = 0u32;
        let mut count = 0;
        let mut out = Vec::new();
        for c in text.bytes() {
            bits = (bits << 6) | u32::from(value(c));
            count += 6;
            if count >= 8 {
                count -= 8;
                out.push((bits >> count) as u8);
            }
        }
        out
    }

    fn param(url: &str, key: &str) -> String {
        url.split_once('?')
            .unwrap()
            .1
            .split('&')
            .find_map(|pair| pair.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("no {key} in {url}"))
            .to_owned()
    }

    fn vsrid_of(url: &str) -> LensOverlayRequestId {
        LensOverlayRequestId::decode(&*base64url_decode(&param(url, "vsrid"))).unwrap()
    }

    fn sent(body: &[u8]) -> LensOverlayServerRequest {
        LensOverlayServerRequest::decode(body).unwrap()
    }

    #[test]
    fn urls_are_byte_for_byte_the_ones_chrome_lens_py_builds() {
        // Produced by chrome-lens-py's build_search_url / text_search_url with
        // the same arguments: the two implementations must not drift apart.
        assert_eq!(
            build_search_url("S1", "V-_1", SearchMode::Visual, "", None, None),
            "https://www.google.com/search?q=&lns_mode=un&lns_fp=1&lns_surface=42&gsessionid=S1&udm=26&vsrid=V-_1&source=chrome.cr.ctxi"
        );
        assert_eq!(
            build_search_url(
                "S1",
                "V",
                SearchMode::Visual,
                "what is this?  ",
                Some("ru"),
                Some(true)
            ),
            "https://www.google.com/search?q=what+is+this%3F&lns_mode=mu&lns_fp=1&lns_surface=42&gsessionid=S1&udm=24&vsrid=V&source=chrome.cr.ctxi&hl=ru&cs=1"
        );
        assert_eq!(
            build_search_url("S1", "V", SearchMode::Ai, "кто это?", None, None),
            "https://www.google.com/search?q=%D0%BA%D1%82%D0%BE+%D1%8D%D1%82%D0%BE%3F&lns_mode=mu&lns_fp=1&lns_surface=42&gsessionid=S1&udm=50&vsrid=V&source=chrome.cr.ctxi"
        );
        assert_eq!(
            text_search_url(" a&b c ", None, None),
            "https://www.google.com/search?q=a%26b+c&lns_fp=1&lns_mode=text&lns_surface=42"
        );
        assert_eq!(base64url(&[0xFB, 0xFF, 0xBE, 0x01]), "-_--AQ");
    }

    #[test]
    fn base64url_matches_rfc_4648_without_padding() {
        let vectors = [
            ("", ""),
            ("f", "Zg"),
            ("fo", "Zm8"),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg"),
            ("fooba", "Zm9vYmE"),
            ("foobar", "Zm9vYmFy"),
        ];
        for (input, expected) in vectors {
            assert_eq!(base64url(input.as_bytes()), expected, "{input:?}");
            assert_eq!(base64url_decode(expected), input.as_bytes());
        }
    }

    #[test]
    fn a_region_past_the_edge_is_clamped_to_the_picture() {
        let [cx, cy, w, h] = clamp_region([0.9, 0.1, 0.4, 0.4]);
        assert!((cx - 0.85).abs() < 1e-6 && (cy - 0.15).abs() < 1e-6);
        assert!((w - 0.3).abs() < 1e-6 && (h - 0.3).abs() < 1e-6);
    }

    #[test]
    fn the_session_request_carries_no_image() {
        let body = cluster_info_request_body().unwrap();
        let request = LensOverlayServerClusterInfoRequest::decode(&*body).unwrap();
        assert!(request.enable_search_session_id);
        assert_eq!(request.surface, Surface::Chromium as i32);
    }

    #[test]
    fn a_reply_without_both_ids_is_not_a_session() {
        let reply = LensOverlayServerClusterInfoResponse {
            server_session_id: "SRV".to_owned(),
            ..Default::default()
        };
        assert!(SearchSession::from_cluster_info(&reply.encode_to_vec()).is_err());
    }

    #[test]
    fn uploads_and_interactions_go_to_crupload_with_the_server_id() {
        assert_eq!(
            session().crupload_url(),
            "https://lensfrontend-pa.googleapis.com/v1/crupload?gsessionid=SRV%2F1"
        );
    }

    #[test]
    fn a_signed_session_keeps_to_the_signed_host() {
        // Its ids were issued there and mean nothing on googleapis.
        let session = session().on_signed_host();
        assert!(session.is_signed());
        assert_eq!(
            session.crupload_url(),
            "https://lensfrontend-pa.clients6.google.com/v1/crupload?gsessionid=SRV%2F1"
        );
        // ...and the client can still sign requests to it.
        assert!(crate::identity::signed_url(&session.crupload_url()).is_some());
    }

    #[test]
    fn the_upload_is_the_first_request_of_the_session() {
        let mut session = session();
        // A target language must not turn a search into a translation.
        let options = ScanOptions::default().translate_to("ru");
        let request = sent(&session.objects_request_body(&image(), &options).unwrap());

        let context = request.objects_request.unwrap().request_context.unwrap();
        let id = context.request_id.unwrap();
        assert_eq!((id.sequence_id, id.image_sequence_id), (Some(1), Some(1)));
        assert_eq!(id.long_context_id, Some(1));
        assert_eq!(id.analytics_id.map(|a| a.len()), Some(16));
        assert!(id.context_id.is_some() && id.time_usec.is_some());
        assert_eq!(
            id.routing_info.and_then(|r| r.server_address).as_deref(),
            Some("route-1")
        );
        let filters = context
            .client_context
            .unwrap()
            .client_filters
            .unwrap()
            .filter;
        assert_eq!(filters.len(), 1);
        assert_eq!(
            filters[0].filter_type,
            Some(LensOverlayFilterType::AutoFilter as i32)
        );
    }

    #[test]
    fn a_whole_picture_search_and_the_url_that_names_it() {
        let mut session = session();
        let options = ScanOptions::default();
        session.objects_request_body(&image(), &options).unwrap();
        let pending = session
            .interaction(
                &image(),
                &options,
                &SearchRequest::new(Selection::WholeImage),
            )
            .unwrap();

        let interaction = sent(&pending.body).interaction_request.unwrap();
        let metadata = interaction.interaction_request_metadata.unwrap();
        assert_eq!(metadata.r#type, InteractionType::RegionSearch as i32);
        let crop = interaction.image_crop.unwrap();
        assert_eq!(crop.image.unwrap().image_content, b"JPEG");
        let zoomed = crop.zoomed_crop.unwrap();
        assert_eq!(
            (zoomed.parent_width, zoomed.parent_height, zoomed.zoom),
            (Some(800), Some(600), Some(1.0))
        );
        let whole = zoomed.crop.unwrap();
        assert_eq!((whole.width, whole.height), (Some(1.0), Some(1.0)));

        let id = interaction.request_context.unwrap().request_id.unwrap();
        assert_eq!(id.sequence_id, Some(2));

        // Addressed by the *search* session id and a request id one step past
        // the interaction, carrying the interaction's analytics id.
        assert_eq!(param(&pending.url, "gsessionid"), "SRCH");
        let named = vsrid_of(&pending.url);
        assert_eq!(named.sequence_id, Some(3));
        assert_eq!(named.analytics_id, id.analytics_id);
        assert_eq!(named.uuid, id.uuid);
    }

    #[test]
    fn a_region_sends_its_own_pixels() {
        let mut session = session();
        let request = SearchRequest::new(Selection::Region {
            region: [0.95, 0.5, 0.2, 0.2],
            crop: Some(b"CROP".to_vec()),
        });
        let pending = session
            .interaction(&image(), &ScanOptions::default(), &request)
            .unwrap();

        let interaction = sent(&pending.body).interaction_request.unwrap();
        assert_eq!(
            interaction.image_crop.unwrap().image.unwrap().image_content,
            b"CROP"
        );
        let selection = interaction
            .interaction_request_metadata
            .unwrap()
            .selection_metadata
            .unwrap()
            .selection
            .unwrap();
        let selection_metadata::Selection::Region(region) = selection else {
            panic!("not a region: {selection:?}");
        };
        let clamped = region.region.unwrap();
        assert!((clamped.center_x.unwrap() - 0.925).abs() < 1e-6);
        assert!((clamped.width.unwrap() - 0.15).abs() < 1e-6);
    }

    #[test]
    fn tapping_an_object_sends_its_id_and_no_pixels() {
        let mut session = session();
        let request = SearchRequest::new(Selection::Object("DetectedObject-1".to_owned()));
        let pending = session
            .interaction(&image(), &ScanOptions::default(), &request)
            .unwrap();

        let interaction = sent(&pending.body).interaction_request.unwrap();
        assert!(interaction.image_crop.is_none());
        let metadata = interaction.interaction_request_metadata.unwrap();
        assert_eq!(metadata.r#type, InteractionType::Tap as i32);
        let Some(selection_metadata::Selection::Object(object)) =
            metadata.selection_metadata.unwrap().selection
        else {
            panic!("not an object");
        };
        assert_eq!(object.object_id, "DetectedObject-1");
    }

    #[test]
    fn words_and_ai_mode_ride_on_the_interaction() {
        let mut session = session();
        let request = SearchRequest::new(Selection::WholeImage).ask("  what manga is this?  ");
        let pending = session
            .interaction(&image(), &ScanOptions::default(), &request)
            .unwrap();

        let metadata = sent(&pending.body)
            .interaction_request
            .unwrap()
            .interaction_request_metadata
            .unwrap();
        assert_eq!(
            metadata
                .query_metadata
                .unwrap()
                .text_query
                .unwrap()
                .query
                .as_deref(),
            Some("what manga is this?")
        );
        assert_eq!(param(&pending.url, "udm"), "50");
    }

    #[test]
    fn each_search_on_one_upload_steps_the_sequence() {
        let mut session = session();
        let options = ScanOptions::default();
        session.objects_request_body(&image(), &options).unwrap();
        let request = SearchRequest::new(Selection::WholeImage);
        let first = session.interaction(&image(), &options, &request).unwrap();
        let second = session.interaction(&image(), &options, &request).unwrap();
        assert_eq!(vsrid_of(&first.url).sequence_id, Some(3));
        assert_eq!(vsrid_of(&second.url).sequence_id, Some(5));
    }

    #[test]
    fn a_server_error_on_the_interaction_is_reported() {
        let ok = LensOverlayServerResponse::default().encode_to_vec();
        assert!(check_interaction_reply(&ok).is_ok());

        let failed = LensOverlayServerResponse {
            error: Some(LensOverlayServerError {
                error_type: 2,
                ..Default::default()
            }),
            ..Default::default()
        };
        let message = check_interaction_reply(&failed.encode_to_vec())
            .unwrap_err()
            .to_string();
        assert!(message.contains("type 2"), "{message}");
    }

    #[test]
    fn detected_objects_come_from_the_upload_reply() {
        let reply = LensOverlayServerResponse {
            objects_response: Some(LensOverlayObjectsResponse {
                overlay_objects: vec![
                    OverlayObject {
                        id: "DetectedObject-1".to_owned(),
                        geometry: Some(Geometry {
                            bounding_box: Some(CenterRotatedBox {
                                center_x: Some(0.25),
                                center_y: Some(0.5),
                                width: Some(0.1),
                                height: Some(0.2),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    // An object with no id cannot be searched for: dropped.
                    OverlayObject::default(),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let objects = detected_objects(&reply.encode_to_vec(), 800, 600).unwrap();
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].id, "DetectedObject-1");
        assert_eq!(objects[0].geometry.unwrap().center_x, 0.25);
    }

    #[test]
    fn a_crop_is_cut_from_the_original_and_encoded_as_jpeg() {
        let original = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            400,
            200,
            image::Rgb([200, 200, 200]),
        ));
        let jpeg = crop_jpeg(&original, [0.5, 0.5, 0.5, 0.5]).unwrap();
        let decoded = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (200, 100));
        assert!(crop_jpeg(&original, [0.5, 0.5, 0.0, 0.0]).is_err());
    }
}
