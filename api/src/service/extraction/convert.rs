//! Converts one document to Markdown with xberg, and with Mistral if it is the OCR engine and
//! xberg finds scanned pages.

use super::settings::{Converter, Settings};
use super::{DocumentExtractor, join_pages, page_marker};
use crate::config::init::OcrEngine;
use crate::config::state::DatabasePool;
use crate::model::document_extraction::DocumentExtraction;
use crate::repository;
use crate::service::mirror;
use crate::service::mistral_ocr::MistralError;
use chrono::Utc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::OwnedSemaphorePermit;

pub(super) const EXTRACTION_TIMEOUT: Duration = Duration::from_mins(10);

/// Shown to the model when a document cannot be converted, the details are only logged.
const FAILED: &str = "The file could not be converted, it may be damaged or encrypted";
/// Shown to the model when a document has no text, e.g. a scan without OCR.
const NO_TEXT: &str = "The file contains no text";
const NO_TEXT_WITHOUT_OCR: &str =
    "The file contains no text. It may be a scan, and text recognition (OCR) is turned off";
/// Shown to the model when Mistral is unavailable for a document converted right away, see
/// [`DocumentExtractor::convert_now`].
const OCR_UNAVAILABLE: &str =
    "The file has scanned pages, and text recognition (OCR) is unavailable right now";

/// Shown to the model when a document converted right away is not done in time, but will be,
/// see [`DocumentExtractor::convert_now`].
const STILL_CONVERTING: &str = "It is still being converted, so the text may be there when the tool returns the file again \
    in a few minutes";

/// Mistral could not be reached, or refused the API key, so the document is converted later.
#[derive(Debug, thiserror::Error)]
#[error("Mistral OCR is unavailable: {0}")]
pub(super) struct OcrUnavailable(pub(super) String);

/// The outcome of [`DocumentExtractor::extract`]. The error of a failed extraction is stored
/// and shown to the model, details are only logged.
#[derive(Debug)]
pub(super) struct Extracted {
    pub(super) extraction: DocumentExtraction,
    pub(super) converter: Converter,
}

/// What xberg made of a document.
struct Native {
    /// Empty if no page has text.
    markdown: String,
    /// Whether xberg recognized pages with OCR.
    ocr: bool,
    /// How much the most scan-like page looks like a scan, from 0 to 1, see
    /// [`crate::RuntimeConfig::ocr_scan_confidence`]. Scored without OCR.
    scan_confidence: Option<f32>,
    /// Whether xberg could not read the text of pages from the file, e.g. for lack of a
    /// character mapping, and made it up.
    made_up_text: bool,
}

impl Native {
    /// Whether a page looks like a scan by `min_confidence`, or has made-up text, as xberg's
    /// `OcrStrategy::ScannedPages` would select pages.
    fn has_scanned_pages(&self, min_confidence: f64) -> bool {
        // Like xberg, which selects the pages scoring at least the threshold as `f32`
        self.made_up_text
            || self
                .scan_confidence
                .is_some_and(|confidence| confidence >= min_confidence as f32)
    }
}

impl DocumentExtractor {
    /// Waits until no other conversion is running.
    async fn permit(&self) -> OwnedSemaphorePermit {
        self.permit
            .clone()
            .acquire_owned()
            .await
            .expect("the semaphore is never closed")
    }

    /// Converts `content` to Markdown and logs the outcome, naming the document `label`. The
    /// error means the document could not be converted now.
    pub(super) async fn extract(
        &self,
        settings: &Settings,
        label: &str,
        content: Vec<u8>,
        mime_type: &str,
    ) -> Result<Extracted, OcrUnavailable> {
        let permit = self.permit().await;
        self.extract_with(settings, permit, label, content, mime_type)
            .await
    }

    /// [`Self::extract`] with the `permit` it waited for.
    async fn extract_with(
        &self,
        settings: &Settings,
        permit: OwnedSemaphorePermit,
        label: &str,
        content: Vec<u8>,
        mime_type: &str,
    ) -> Result<Extracted, OcrUnavailable> {
        // After waiting for the permit, so only the conversion is timed.
        let started = Instant::now();
        let result = self.convert(settings, permit, content, mime_type).await;
        match result.as_ref().map(|extracted| &extracted.extraction) {
            Ok(DocumentExtraction::Completed { .. }) => {
                tracing::info!("Converted {label} in {:?}", started.elapsed())
            }
            Ok(DocumentExtraction::Failed { error }) => tracing::info!(
                "Could not convert {label} in {:?}: {error}",
                started.elapsed()
            ),
            Err(error) => tracing::warn!("Did not convert {label}, trying again later: {error}"),
        }
        result
    }

    /// Converts `content`, a document of `mime_type` (see [`super::document_type`]), right
    /// away, e.g. a file a tool of an MCP server returned. The extraction is stored by the
    /// content's blob like those of repositories, so a file is converted once, and kept for
    /// [`super::MCP_DOCUMENT_RETENTION`] after it was last returned (see
    /// [`super::remove_unused`]). Waits for a conversion that is running, but fails if it is
    /// not done within `timeout` with the wait, and names the document `label` in the logs. A
    /// conversion that has started when the time is up keeps going and stores its result, so
    /// the next call with the same file gets it. The stored extractions only save work, so
    /// errors of the database are logged, and the document converted without them.
    pub(crate) async fn convert_now(
        self: &Arc<Self>,
        db: &DatabasePool,
        label: &str,
        content: Vec<u8>,
        mime_type: &'static str,
        timeout: Duration,
    ) -> DocumentExtraction {
        let deadline = tokio::time::Instant::now() + timeout;
        let settings = self.settings();
        let hashed = tokio::task::spawn_blocking(move || {
            let blob_oid = mirror::blob_oid(&content);
            (content, blob_oid)
        })
        .await;
        let (content, blob_oid) = match hashed {
            Ok((content, Ok(blob_oid))) => (content, Some(blob_oid)),
            Ok((content, Err(e))) => {
                tracing::error!("Failed to hash {label}, converting it without storing it: {e}");
                (content, None)
            }
            Err(e) => {
                tracing::error!("Hashing {label} failed: {e}");
                return failed(FAILED);
            }
        };
        let label = match &blob_oid {
            Some(blob_oid) => format!("{label} ({blob_oid})"),
            None => label.to_string(),
        };
        if let Some(blob_oid) = &blob_oid {
            // Before reading the extraction, so it is not removed in between.
            let used = repository::document::use_mcp_document(db, blob_oid, Utc::now()).await;
            if let Err(e) = used {
                tracing::error!("Failed to record that an MCP tool returned {label}: {e}");
            }
        }
        let stored = || stored_extraction(db, blob_oid.as_deref(), &settings.current, &label);
        if let Some(extraction) = stored().await {
            return extraction;
        }
        let Ok(permit) = tokio::time::timeout_at(deadline, self.permit()).await else {
            tracing::info!("Did not convert {label} within {timeout:?}, it waited for others");
            return failed(&too_slow(timeout));
        };
        // Another call may have converted the same file in the meantime.
        if let Some(extraction) = stored().await {
            return extraction;
        }
        let task = tokio::spawn({
            let extractor = self.clone();
            let db = db.clone();
            let label = label.clone();
            async move {
                let extracted = extractor
                    .extract_with(&settings, permit, &label, content, mime_type)
                    .await;
                let Extracted {
                    extraction,
                    converter,
                } = match extracted {
                    Ok(extracted) => extracted,
                    // Logged by `extract_with`, and not stored, so the next call tries again.
                    Err(_) => return failed(OCR_UNAVAILABLE),
                };
                if let Some(blob_oid) = blob_oid {
                    let extractor = settings.extractor_of(converter);
                    let saved = repository::document::save_extraction(
                        &db,
                        &blob_oid,
                        &extraction,
                        extractor,
                    )
                    .await;
                    if let Err(e) = saved {
                        tracing::error!("Failed to store the extraction of {label}: {e}");
                    }
                }
                extraction
            }
        });
        match tokio::time::timeout_at(deadline, task).await {
            Ok(Ok(extraction)) => extraction,
            Ok(Err(e)) => {
                tracing::error!("Converting {label} panicked: {e}");
                failed(FAILED)
            }
            Err(_) => {
                tracing::info!(
                    "Did not convert {label} within {timeout:?}, it is still converting"
                );
                failed(&format!("{}. {STILL_CONVERTING}", too_slow(timeout)))
            }
        }
    }

    /// See [`Self::extract`].
    async fn convert(
        &self,
        settings: &Settings,
        permit: OwnedSemaphorePermit,
        content: Vec<u8>,
        mime_type: &str,
    ) -> Result<Extracted, OcrUnavailable> {
        let mistral = settings
            .ocr
            .as_ref()
            .filter(|ocr| ocr.engine == OcrEngine::Mistral);
        // Only needed again if xberg finds scanned pages.
        let original = mistral.map(|_| content.clone());
        let by_xberg = |extraction| Extracted {
            extraction,
            converter: Converter::Xberg,
        };
        let native = match convert_natively(&settings.config, permit, content, mime_type).await {
            Ok(native) => native,
            Err(error) => return Ok(by_xberg(DocumentExtraction::Failed { error })),
        };
        if let (Some(ocr), Some(original)) = (mistral, original)
            && native.has_scanned_pages(ocr.scan_confidence)
        {
            return Ok(Extracted {
                extraction: self.recognize_with_mistral(&original).await?,
                converter: Converter::Mistral,
            });
        }
        if native.markdown.trim().is_empty() {
            let error = match settings.ocr {
                None => NO_TEXT_WITHOUT_OCR,
                Some(_) => NO_TEXT,
            };
            return Ok(by_xberg(failed(error)));
        }
        Ok(by_xberg(DocumentExtraction::Completed {
            markdown: native.markdown,
            ocr: native.ocr,
        }))
    }

    async fn recognize_with_mistral(
        &self,
        content: &[u8],
    ) -> Result<DocumentExtraction, OcrUnavailable> {
        let Some(mistral) = &self.mistral else {
            // Prevented by `RuntimeConfig::validate_ocr_engine`.
            return Err(OcrUnavailable(
                "OCR_ENGINE is mistral, but OCR_API_KEY_MISTRAL is not set".to_string(),
            ));
        };
        match mistral.recognize(content).await.map(join_pages) {
            Ok(markdown) if markdown.is_empty() => Ok(failed(NO_TEXT)),
            Ok(markdown) => Ok(DocumentExtraction::Completed {
                markdown,
                ocr: true,
            }),
            Err(MistralError::Rejected(error)) => {
                tracing::warn!("Mistral could not convert a document: {error}");
                Ok(failed(FAILED))
            }
            Err(MistralError::Unavailable(error)) => Err(OcrUnavailable(error)),
        }
    }
}

/// The extraction of the document with `blob_oid` if one of `extractors` made it, see
/// [`DocumentExtractor::convert_now`]. An error of the database is only logged, as `None`.
async fn stored_extraction(
    db: &DatabasePool,
    blob_oid: Option<&str>,
    extractors: &[String],
    label: &str,
) -> Option<DocumentExtraction> {
    let stored = repository::document::get_current_extraction(db, blob_oid?, extractors).await;
    match stored {
        Ok(Some(extraction)) => {
            tracing::debug!("Reused the extraction of {label}");
            Some(extraction)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::error!("Failed to read the extraction of {label}: {e}");
            None
        }
    }
}

fn failed(error: &str) -> DocumentExtraction {
    DocumentExtraction::Failed {
        error: error.to_string(),
    }
}

/// The error of a conversion that did not end within `timeout`.
fn too_slow(timeout: Duration) -> String {
    let minutes = timeout.as_millis().div_ceil(60_000);
    let unit = if minutes == 1 { "minute" } else { "minutes" };
    format!("Converting the file took longer than {minutes} {unit}")
}

/// Converts `content` to Markdown with xberg. The permit is moved into the task, so a timed
/// out conversion keeps it until it ends.
async fn convert_natively(
    config: &Arc<xberg::ExtractionConfig>,
    permit: OwnedSemaphorePermit,
    content: Vec<u8>,
    mime_type: &str,
) -> Result<Native, String> {
    let task_config = config.clone();
    let input = xberg::ExtractInput::from_bytes(content, mime_type, None);
    let runtime = tokio::runtime::Handle::current();
    // On a blocking thread, in case xberg does CPU-bound work on the async one, and so a
    // panic only fails this document.
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        runtime.block_on(xberg::extract(input, &task_config))
    });

    let result = match tokio::time::timeout(EXTRACTION_TIMEOUT, task).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => {
            tracing::error!("Document extraction panicked: {e}");
            return Err(FAILED.to_string());
        }
        Err(_) => return Err(too_slow(EXTRACTION_TIMEOUT)),
    };
    let mut result = result.map_err(|e| {
        tracing::warn!("Document extraction failed: {e}");
        FAILED.to_string()
    })?;
    if let Some(error) = result.errors.first() {
        tracing::warn!("Document extraction failed: {}", error.message);
        return Err(FAILED.to_string());
    }
    match result.results.pop() {
        Some(document) => {
            let pdf = match &document.metadata.format {
                Some(xberg::FormatMetadata::Pdf(pdf)) => Some(pdf),
                _ => None,
            };
            Ok(Native {
                // xberg reports `Mixed` when OCR replaced the text of the scanned pages, even
                // if that was every page, so `Ocr` and `Mixed` are not told apart.
                ocr: document
                    .extraction_method
                    .is_some_and(xberg::ExtractionMethod::used_ocr),
                scan_confidence: pdf.and_then(|pdf| pdf.scanned_confidence),
                made_up_text: pdf
                    .and_then(|pdf| pdf.fabricated_text_pages.as_ref())
                    .is_some_and(|pages| !pages.is_empty()),
                markdown: match split_pages(&document.content) {
                    Some(pages) => join_pages((1..).zip(pages)),
                    None => document.content,
                },
            })
        }
        None => {
            tracing::warn!("Document extraction returned no document");
            Err(FAILED.to_string())
        }
    }
}

/// The pages of `markdown` as xberg returns it: each after its [`page_marker`] (see
/// `extraction_config`), which xberg puts right in front of the first line of the page.
/// `None` if `markdown` does not start with the marker of page 1, so it is kept as it is.
fn split_pages(markdown: &str) -> Option<Vec<&str>> {
    let mut rest = markdown.trim_start().strip_prefix(&page_marker(1))?;
    let mut pages = Vec::new();
    for next in 2.. {
        match rest.split_once(&page_marker(next)) {
            Some((page, after)) => {
                pages.push(page);
                rest = after;
            }
            None => break,
        }
    }
    pages.push(rest);
    Some(pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::init::OcrConfig;
    use crate::service::extraction::SAMPLE_SCAN;
    use crate::service::extraction::tests::ocr;
    use crate::service::mistral_ocr::mock;
    use crate::service::tools::test_db;
    use axum::http::StatusCode;
    use serde_json::json;

    const PDF: &str = "application/pdf";
    const TEXT_PDF: &[u8] = include_bytes!("../../../tests/fixtures/text.pdf");
    const PAGES_PDF: &[u8] = include_bytes!("../../../tests/fixtures/pages.pdf");

    async fn extract_with(
        extractor: &DocumentExtractor,
        pdf: &[u8],
    ) -> Result<Extracted, OcrUnavailable> {
        extractor
            .extract(&extractor.settings(), "test.pdf", pdf.to_vec(), PDF)
            .await
    }

    async fn extract(ocr: Option<&OcrConfig>, pdf: &[u8]) -> DocumentExtraction {
        let extracted = extract_with(&DocumentExtractor::new(ocr, None), pdf)
            .await
            .unwrap();
        assert_eq!(extracted.converter, Converter::Xberg);
        extracted.extraction
    }

    /// The Markdown of `extraction` and whether OCR was used.
    fn completed(extraction: DocumentExtraction) -> (String, bool) {
        match extraction {
            DocumentExtraction::Completed { markdown, ocr } => (markdown, ocr),
            DocumentExtraction::Failed { error } => panic!("expected Markdown, got {error:?}"),
        }
    }

    /// Extracts with [`OcrEngine::Mistral`], which responds with `status` and `body`, and
    /// returns how often it was called.
    async fn extract_with_mistral(
        status: StatusCode,
        body: serde_json::Value,
        pdf: &[u8],
    ) -> (Result<Extracted, OcrUnavailable>, usize) {
        let (mistral, requests) = mock::serve(status, body).await;
        let ocr = ocr(OcrEngine::Mistral, &["eng"]);
        let extractor = DocumentExtractor::new(Some(&ocr), Some(mistral));
        let result = extract_with(&extractor, pdf).await;
        let calls = requests.lock().unwrap().len();
        (result, calls)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn converts_now_within_the_timeout() {
        let extractor = Arc::new(DocumentExtractor::new(None, None));
        let db = test_db();
        let convert = |pdf: &[u8], timeout| {
            extractor.convert_now(&db, "test.pdf", pdf.to_vec(), PDF, timeout)
        };
        let extraction = convert(TEXT_PDF, Duration::from_mins(2)).await;
        assert!(completed(extraction).0.contains("The rate limit is 42"));

        // Waiting for a conversion that is running counts.
        let running = extractor.permit().await;
        let extraction = convert(PAGES_PDF, Duration::from_millis(50)).await;
        assert_eq!(
            extraction,
            DocumentExtraction::Failed {
                error: "Converting the file took longer than 1 minute".to_string()
            }
        );
        // A file converted before is not converted again.
        let extraction = convert(TEXT_PDF, Duration::from_millis(50)).await;
        assert!(completed(extraction).0.contains("The rate limit is 42"));
        drop(running);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn converts_now_when_the_database_fails() {
        let extractor = Arc::new(DocumentExtractor::new(None, None));
        // Without the tables, so every query fails.
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        let extraction = extractor
            .convert_now(
                &db,
                "test.pdf",
                TEXT_PDF.to_vec(),
                PDF,
                Duration::from_mins(2),
            )
            .await;
        assert!(completed(extraction).0.contains("The rate limit is 42"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stores_conversions_that_run_out_of_time() {
        let extractor = Arc::new(DocumentExtractor::new(None, None));
        let db = test_db();
        // Started right away, since no other conversion is running, but not done.
        let extraction = extractor
            .convert_now(&db, "test.pdf", TEXT_PDF.to_vec(), PDF, Duration::ZERO)
            .await;
        assert_eq!(
            extraction,
            DocumentExtraction::Failed {
                error: format!(
                    "Converting the file took longer than 0 minutes. {STILL_CONVERTING}"
                )
            }
        );
        let blob_oid = mirror::blob_oid(TEXT_PDF).unwrap();
        let current = &extractor.settings().current;
        let stored = tokio::time::timeout(Duration::from_mins(1), async {
            loop {
                let stored = repository::document::get_current_extraction(&db, &blob_oid, current)
                    .await
                    .unwrap();
                match stored {
                    Some(stored) => break stored,
                    None => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .unwrap();
        assert!(completed(stored).0.contains("The rate limit is 42"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn keeps_conversions_while_mcp_tools_return_them() {
        let extractor = Arc::new(DocumentExtractor::new(None, None));
        let db = test_db();
        extractor
            .convert_now(
                &db,
                "test.pdf",
                TEXT_PDF.to_vec(),
                PDF,
                Duration::from_mins(2),
            )
            .await;
        let blob_oid = mirror::blob_oid(TEXT_PDF).unwrap();
        let current = &extractor.settings().current;
        let stored = async || {
            repository::document::get_current_extraction(&db, &blob_oid, current)
                .await
                .unwrap()
                .is_some()
        };
        let removed_at = async |at: chrono::DateTime<Utc>| {
            let forgotten = at - super::super::MCP_DOCUMENT_RETENTION;
            repository::document::delete_unused_mcp_documents(&db, forgotten)
                .await
                .unwrap();
            repository::document::delete_unused_extractions(&db, at)
                .await
                .unwrap();
        };

        // Kept for the retention after the last use, however old the extraction.
        removed_at(Utc::now() + Duration::from_hours(24 * 29)).await;
        assert!(stored().await);
        removed_at(Utc::now() + Duration::from_hours(24 * 31)).await;
        assert!(!stored().await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn extracts_text() {
        let (markdown, ocr) = completed(extract(None, TEXT_PDF).await);
        assert_eq!(
            markdown,
            "<!-- page 1 -->\n\nRepolupe PDF test The rate limit is 42 requests."
        );
        assert!(!ocr);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn marks_pages() {
        let (markdown, _) = completed(extract(None, PAGES_PDF).await);
        assert_eq!(
            markdown,
            "<!-- page 1 -->\n\nRepolupe manual Chapter 1: Setup\n\n\
            <!-- page 2 -->\n\nChapter 2: Limits The rate limit is 42 requests.\n\n\
            <!-- page 3 -->\n\nChapter 3: Support"
        );
    }

    #[test]
    fn splits_pages() {
        assert_eq!(
            split_pages("<!-- page 1 --># Title\n\n<!-- page 2 -->\n\n<!-- page 3 -->Text\n"),
            Some(vec!["# Title\n\n", "\n\n", "Text\n"])
        );
        assert_eq!(split_pages("<!-- page 1 -->"), Some(vec![""]));
        // Not a marker of xberg, which numbers the pages in order
        assert_eq!(
            split_pages("<!-- page 1 -->See <!-- page 7 -->"),
            Some(vec!["See <!-- page 7 -->"])
        );
        assert_eq!(split_pages("Text\n\n<!-- page 1 -->More"), None);
        assert_eq!(split_pages(""), None);
    }

    #[cfg(feature = "local-ocr")]
    #[tokio::test(flavor = "multi_thread")]
    async fn extracts_text_without_ocr_when_enabled() {
        let ocr = ocr(OcrEngine::Tesseract, &["eng"]);
        let (markdown, ocr) = completed(extract(Some(&ocr), TEXT_PDF).await);
        assert!(markdown.contains("42 requests"), "{markdown}");
        assert!(!ocr);
    }

    #[cfg(feature = "local-ocr")]
    #[tokio::test(flavor = "multi_thread")]
    async fn recognizes_scans() {
        let pdf = SAMPLE_SCAN;
        let ocr = ocr(OcrEngine::Tesseract, &["eng"]);
        let (markdown, ocr) = completed(extract(Some(&ocr), pdf).await);
        assert!(markdown.starts_with("<!-- page 1 -->\n\n"), "{markdown}");
        assert!(markdown.contains("invoice 7731"), "{markdown}");
        assert!(markdown.contains("125 USD"), "{markdown}");
        assert!(ocr);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recognizes_scans_with_mistral() {
        let response = mock::pages(&["# Invoice 7731", "![img-0.jpeg](img-0.jpeg)\n\n125 USD"]);
        let (result, calls) = extract_with_mistral(StatusCode::OK, response, SAMPLE_SCAN).await;
        let extracted = result.unwrap();
        assert_eq!(extracted.converter, Converter::Mistral);
        let (markdown, ocr) = completed(extracted.extraction);
        assert_eq!(
            markdown,
            "<!-- page 1 -->\n\n# Invoice 7731\n\n<!-- page 2 -->\n\n125 USD"
        );
        assert!(ocr);
        assert_eq!(calls, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sends_only_scans_to_mistral() {
        let response = mock::pages(&["Recognized"]);
        let (result, calls) = extract_with_mistral(StatusCode::OK, response, TEXT_PDF).await;
        let extracted = result.unwrap();
        assert_eq!(extracted.converter, Converter::Xberg);
        let (markdown, ocr) = completed(extracted.extraction);
        assert!(markdown.contains("42 requests"), "{markdown}");
        assert!(!ocr);
        assert_eq!(calls, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stores_documents_mistral_rejects() {
        let error = json!({"object": "error", "message": "Invalid document"});
        let (result, _) =
            extract_with_mistral(StatusCode::UNPROCESSABLE_ENTITY, error, SAMPLE_SCAN).await;
        let extracted = result.unwrap();
        assert_eq!(extracted.converter, Converter::Mistral);
        assert_eq!(
            extracted.extraction,
            failed("The file could not be converted, it may be damaged or encrypted")
        );

        let (result, _) =
            extract_with_mistral(StatusCode::OK, mock::pages(&[" "]), SAMPLE_SCAN).await;
        let extracted = result.unwrap();
        assert_eq!(extracted.converter, Converter::Mistral);
        assert_eq!(extracted.extraction, failed("The file contains no text"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn defers_documents_when_mistral_is_unavailable() {
        let error = json!({"object": "error", "message": "Rate limit exceeded", "code": "1300"});
        let (result, _) =
            extract_with_mistral(StatusCode::TOO_MANY_REQUESTS, error, SAMPLE_SCAN).await;
        let Err(OcrUnavailable(message)) = result else {
            panic!("expected Mistral to be unavailable, got {result:?}");
        };
        assert!(message.contains("Rate limit exceeded"), "{message}");
    }

    #[cfg(feature = "local-ocr")]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "downloads the PaddleOCR models"]
    async fn recognizes_scans_with_paddle() {
        let pdf = SAMPLE_SCAN;
        let ocr = ocr(OcrEngine::Paddle, &["eng"]);
        let (markdown, ocr) = completed(extract(Some(&ocr), pdf).await);
        assert!(markdown.contains("invoice 7731"), "{markdown}");
        assert!(markdown.contains("125 USD"), "{markdown}");
        assert!(ocr);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn skips_scans_without_ocr() {
        let pdf = SAMPLE_SCAN;
        assert_eq!(
            extract(None, pdf).await,
            failed(
                "The file contains no text. It may be a scan, and text recognition (OCR) is turned off"
            )
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejects_damaged_files() {
        assert_eq!(
            extract(None, b"%PDF-1.4\nnot really").await,
            failed("The file could not be converted, it may be damaged or encrypted")
        );
    }
}
