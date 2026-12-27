//! Page export primitives: screenshots, PDF printing, MHTML snapshots, and base64 encoding.

use chromiumoxide::cdp::browser_protocol::io::{CloseParams, ReadParams};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureSnapshotFormat, CaptureSnapshotParams, PrintToPdfParams,
};

use super::NetworkResponse;
use crate::client::FetchResult;
use crate::error::FetchError;

/// What a screenshot captures.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScreenshotOptions {
    /// The whole scrollable page instead of the 1280x720 viewport.
    pub full_page: bool,
    /// JPEG at quality 80 instead of PNG.
    pub jpeg: bool,
}

/// A screenshot of a rendered page.
#[derive(Debug, Clone)]
pub struct Screenshot {
    /// The encoded PNG or JPEG image.
    pub image: Vec<u8>,
    /// HTTP status of the page's document.
    pub status: u16,
    /// The page's URL after redirects.
    pub url: String,
}

impl Screenshot {
    /// The image in standard base64, as MCP image content carries it.
    pub fn base64(&self) -> String {
        base64(&self.image)
    }
}

/// A render that kept its network responses; see [`Renderer::capture`].
#[derive(Debug, Clone)]
pub struct Captured {
    pub page: FetchResult,
    /// The values of the `executeJavascript` steps, the hosted API's `js_results`.
    pub js_results: Vec<serde_json::Value>,
    /// The kept responses, in the order they arrived.
    pub network: Vec<NetworkResponse>,
}

/// Paper size of a PDF.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Paper {
    /// US Letter, 8.5x11 inches.
    #[default]
    Letter,
    /// A4, 210x297 mm.
    A4,
}

/// How a page is printed to PDF. Start from `PdfOptions::default()` and
/// set the fields you need.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct PdfOptions {
    /// Paper size, US Letter by default.
    pub paper: Paper,
    /// Turn the paper sideways.
    pub landscape: bool,
    /// Print background colors and images, which browsers leave out by default.
    pub print_background: bool,
    /// Zoom of the page content, from 0.1 to 2.
    pub scale: f64,
}

impl PdfOptions {
    pub(super) fn check(&self) -> Result<(), FetchError> {
        if (0.1..=2.0).contains(&self.scale) {
            Ok(())
        } else {
            Err(FetchError::Build(format!(
                "PDF scale must be between 0.1 and 2, got {}",
                self.scale
            )))
        }
    }
}

impl Default for PdfOptions {
    fn default() -> Self {
        Self {
            paper: Paper::default(),
            landscape: false,
            print_background: false,
            scale: 1.0,
        }
    }
}

/// A rendered page printed to PDF. The file itself went to the writer the
/// print was given.
#[derive(Debug, Clone)]
pub struct Pdf {
    /// Size of the PDF in bytes.
    pub bytes: u64,
    /// HTTP status of the page's document.
    pub status: u16,
    /// The page's URL after redirects.
    pub url: String,
}

/// A rendered page saved as MHTML: one file with the page and the images,
/// styles and frames it loaded, which a browser opens offline. The file
/// itself went to the writer the capture was given.
#[derive(Debug, Clone)]
pub struct Mhtml {
    /// Size of the file in bytes.
    pub bytes: u64,
    /// HTTP status of the page's document.
    pub status: u16,
    /// The page's URL after redirects.
    pub url: String,
}

/// `bytes` in standard base64, as MCP image and resource content carries them.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n =
            chunk.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub(super) async fn copy_pdf(
    page: &chromiumoxide::Page,
    params: PrintToPdfParams,
    out: &mut (dyn std::io::Write + Send),
) -> Result<u64, String> {
    let printed = page.execute(params).await.map_err(|e| match e {
        chromiumoxide::error::CdpError::Chrome(e) if e.message.contains("Printing failed") => {
            "Chrome could not print the page: it navigated away while printing, or it is too large to print".to_string()
        }
        e => e.to_string(),
    })?;
    let handle = printed
        .result
        .stream
        .ok_or("Chrome printed the PDF without a stream")?;
    let mut bytes = 0;
    let copied = loop {
        let mut read = ReadParams::new(handle.clone());
        read.size = Some(1 << 20);
        let chunk = match page.execute(read).await {
            Ok(chunk) => chunk.result,
            Err(e) => break Err(e.to_string()),
        };
        let data = if chunk.base64_encoded == Some(true) {
            match chromiumoxide::utils::base64::decode(&chunk.data) {
                Ok(data) => data,
                Err(e) => break Err(e.to_string()),
            }
        } else {
            chunk.data.into_bytes()
        };
        if let Err(e) = out.write_all(&data) {
            break Err(format!("writing the PDF failed: {e}"));
        }
        bytes += data.len() as u64;
        if chunk.eof {
            break Ok(bytes);
        }
    };
    let _ = page.execute(CloseParams::new(handle)).await;
    copied
}

pub(super) async fn copy_mhtml(
    page: &chromiumoxide::Page,
    out: &mut (dyn std::io::Write + Send),
) -> Result<u64, String> {
    let params = CaptureSnapshotParams::builder()
        .format(CaptureSnapshotFormat::Mhtml)
        .build();
    let saved = page.execute(params).await.map_err(|e| e.to_string())?;
    for chunk in saved.result.data.as_bytes().chunks(1 << 20) {
        out.write_all(chunk)
            .map_err(|e| format!("writing the MHTML failed: {e}"))?;
    }
    Ok(saved.result.data.len() as u64)
}
