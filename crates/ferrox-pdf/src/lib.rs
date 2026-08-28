//! ferrox-pdf — PDF text extraction
//!
//! **Dormant: nothing in the workspace depends on this crate today.** WebView2
//! renders PDFs natively, so ferrox no longer needs its own viewer. The crate is
//! kept because text extraction is still the cheapest way to get PDF content
//! into an AI prompt — see `docs/modules/ferrox-pdf.md` for the decision to
//! either wire it back up or drop it.
//!
//! Text extraction via lopdf (always available).
//! Pixel-perfect rendering via pdfium-render (requires the `pdfium` feature and
//! the pdfium shared library next to the binary at runtime).

use anyhow::Result;

// ── PDF document ──────────────────────────────────────────────────────────────

/// A loaded PDF document.
pub struct PdfDocument {
    inner:     lopdf::Document,
    raw_bytes: Vec<u8>,
}

/// Text content of a single page.
#[derive(Debug, Clone)]
pub struct PdfPage {
    pub page_number: u32,
    pub text:        String,
}

impl PdfDocument {
    /// Load a PDF from bytes (e.g. from ferrox-net's FetchResponse).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let inner     = lopdf::Document::load_mem(bytes)?;
        let raw_bytes = bytes.to_vec();
        Ok(Self { inner, raw_bytes })
    }

    /// Total number of pages.
    pub fn page_count(&self) -> u32 {
        self.inner.get_pages().len() as u32
    }

    /// Extract the text content of every page.
    /// Useful for passing to the Claude AI sidebar for summarisation.
    pub fn extract_text(&self) -> Result<Vec<PdfPage>> {
        let pages = self.inner.get_pages();
        let mut result = Vec::new();

        for (i, (page_num, _)) in pages.iter().enumerate() {
            let text = self.inner
                .extract_text(&[*page_num])
                .unwrap_or_default();

            result.push(PdfPage {
                page_number: (i + 1) as u32,
                text,
            });
        }

        Ok(result)
    }

    /// Extract just the title from PDF metadata, if present.
    pub fn title(&self) -> Option<String> {
        self.inner
            .trailer
            .get(b"Info")
            .ok()
            .and_then(|obj| obj.as_reference().ok())
            .and_then(|r| self.inner.get_object(r).ok())
            .and_then(|obj| obj.as_dict().ok())
            .and_then(|dict| dict.get(b"Title").ok())
            .and_then(|obj| obj.as_str().ok())
            .map(|s| String::from_utf8_lossy(s).into_owned())
    }
}

/// A rendered PDF page as raw RGBA pixels.
pub struct RenderedPage {
    pub width:  u32,
    pub height: u32,
    /// Row-major RGBA bytes, `width * height * 4` bytes.
    pub pixels: Vec<u8>,
}

impl PdfDocument {
    /// Render page `page_index` (0-based) to RGBA pixels at the given scale.
    ///
    /// `scale` is dots-per-point: 1.0 = 72 dpi, 2.0 = 144 dpi (retina), etc.
    ///
    /// Requires the `pdfium` Cargo feature. Returns an error if pdfium is
    /// not enabled or the shared library is not found at runtime.
    pub fn render_page(&self, _page_index: u32, _scale: f32) -> Result<RenderedPage> {
        let _ = &self.raw_bytes; // used by pdfium feature
        #[cfg(feature = "pdfium")]
        {
            use pdfium_render::prelude::*;

            // Load pdfium from the shared library next to the binary.
            let pdfium = Pdfium::new(
                Pdfium::bind_to_library(
                    Pdfium::pdfium_platform_library_name_at_path("./")
                ).or_else(|_| Pdfium::bind_to_system_library())?
            );

            let doc = pdfium.load_pdf_from_bytes(&self.raw_bytes, None)?;

            let page = doc.pages().get(_page_index as u16)?;
            let w = (page.width().value  * _scale) as u32;
            let h = (page.height().value * _scale) as u32;

            let config = PdfRenderConfig::new()
                .set_target_size(w, h)
                .render_form_data(true)
                .render_annotations(true);

            let bitmap = page.render_with_config(&config)?;
            let dynamic = bitmap.as_image();
            let rgba = image::DynamicImage::from(dynamic).to_rgba8();
            let pixels = rgba.into_raw();

            return Ok(RenderedPage { width: w, height: h, pixels });
        }

        #[allow(unreachable_code)]
        Err(anyhow::anyhow!(
            "pdfium feature not enabled — rebuild with `--features pdfium` \
             and place pdfium.dll next to the binary"
        ))
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_invalid_pdf() {
        let result = PdfDocument::from_bytes(b"this is not a pdf");
        assert!(result.is_err());
    }
}
