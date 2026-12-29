use anyhow::{Context, Result};
use async_trait::async_trait;
use axiom_shared::{PdfPageThumbnailDto, TaskPriority};
use base64::Engine as _;
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{render, PixmapSettings, RenderCache, RenderSettings};
use image::{DynamicImage, GenericImageView, ImageFormat};
use lopdf::{Document as LoDocument, Object, ObjectId};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Semaphore;

pub const OCR_PAGE_CONCURRENCY: usize = 3;
pub const PDF_MAX_RENDER_EDGE_PX: f32 = 1650.0;

static RE_SIG_CUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:signature|signatory|signed\s+on\s+behalf|imza|kaşe|kase|mühür|muhur|stamp|seal|adına\s+imzalanmıştır|yetkili)",
    )
    .expect("valid RE_SIG_CUE regex")
});
static RE_CID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\(cid:\d+\)").expect("valid RE_CID regex"));
static RE_WATERMARK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(scanned\s+by\s+camscanner|camscanner|adobe\s+scan|genius\s+scan|tapscanner|fast\s+scanner)",
    )
    .expect("valid RE_WATERMARK regex")
});
static RE_FIN_FILENAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(financial|bilan|balance|budget|bütçe|butce|mali|fatura|invoice)")
        .expect("valid RE_FIN_FILENAME regex")
});
static RE_ESIG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(elektronik\s+imza|e-imza|sayfa\s+\d+|page\s+\d+)")
        .expect("valid RE_ESIG regex")
});
static RE_TESS_ROTATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Rotate:\s*(-?\d+)").expect("valid RE_TESS_ROTATE regex"));
static RE_TESS_CONF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)Orientation confidence:\s*([\d.]+)").expect("valid RE_TESS_CONF regex")
});
static RE_GIBBERISH_KW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:fatura|sözleşme|teklif|sipariş|ödeme|tarih|madde|sayfa|rapor|mali|gelir|gider|bilanço|toplam|türkiye|türk|ankara|istanbul|project|report|budget|invoice|contract|payment|total|december|statement|balance|sheet)",
    )
    .expect("valid RE_GIBBERISH_KW regex")
});
static RE_PAGE_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^--- Page (\d+)([^\n]*?)---").expect("valid RE_PAGE_HEADER regex")
});

#[async_trait]
pub trait VisionOcrProvider: Send + Sync {
    async fn is_vision_available(&self, user_id: Option<&str>) -> bool;
    async fn extract_text_from_png(
        &self,
        png_base64: &str,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> anyhow::Result<Option<String>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotatedPageHint {
    pub page: usize,
    pub angle: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotatedPagesMetadata {
    #[serde(default)]
    pub hints: Vec<RotatedPageHint>,
    #[serde(default)]
    pub applied: BTreeMap<usize, i32>,
}

impl RotatedPagesMetadata {
    pub fn from_json_str(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "{}" {
            return Self::default();
        }
        if let Ok(meta) = serde_json::from_str::<Self>(trimmed) {
            return meta;
        }
        if let Ok(hints) = serde_json::from_str::<Vec<RotatedPageHint>>(trimmed) {
            return Self {
                hints,
                applied: BTreeMap::new(),
            };
        }
        Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnomalyEvaluation {
    pub is_flagged: bool,
    pub category: Option<String>,
    pub severity: Option<String>,
    pub reason: Option<String>,
}

impl AnomalyEvaluation {
    pub fn clean() -> Self {
        Self {
            is_flagged: false,
            category: None,
            severity: None,
            reason: None,
        }
    }

    fn flagged(category: &str, severity: &str, reason: String) -> Self {
        Self {
            is_flagged: true,
            category: Some(category.to_string()),
            severity: Some(severity.to_string()),
            reason: Some(reason),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DigitalPdfExtractResult {
    pub extracted_text: String,
    pub page_count: usize,
    pub total_chars: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessPdfResult {
    pub extracted_text: String,
    pub original_text: String,
    pub ocr_text: String,
    pub ocr_status: String,
    pub total_chars: usize,
    pub page_count: usize,
    pub blank_pages: Vec<usize>,
    pub rotated_pages: Vec<RotatedPageHint>,
    pub needs_manual_rotation: bool,
    pub duplex_artifact_detected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anomaly_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anomaly_severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anomaly_reason: Option<String>,
    #[serde(skip)]
    pub cancelled: bool,
}

impl ProcessPdfResult {
    /// Maps internal OCR status into the strict `004_emails_attachments_actions.sql` CHECK constraint:
    /// `'pending' | 'processing' | 'completed' | 'skipped' | 'failed'`.
    pub fn db_ocr_status(&self) -> &'static str {
        if self.total_chars == 0 && self.ocr_status == "failed" {
            "failed"
        } else {
            "completed"
        }
    }
}

#[derive(Clone)]
pub struct OcrService {
    tessdata_dir: Option<PathBuf>,
    tesseract_bin: Option<PathBuf>,
    page_semaphore: Arc<Semaphore>,
}

impl OcrService {
    pub fn new(data_dir: &Path) -> Self {
        let mut tessdata_candidates = vec![data_dir.join(".tessdata")];
        if let Ok(env_td) = std::env::var("TESSDATA_PREFIX") {
            if !env_td.trim().is_empty() {
                tessdata_candidates.push(PathBuf::from(env_td.trim()));
            }
        }
        tessdata_candidates.push(PathBuf::from("./data/.tessdata"));
        tessdata_candidates
            .push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/.tessdata"));
        tessdata_candidates.push(PathBuf::from("/usr/share/tesseract-ocr/5/tessdata"));
        tessdata_candidates.push(PathBuf::from("/usr/share/tesseract-ocr/4.00/tessdata"));
        tessdata_candidates.push(PathBuf::from("/usr/share/tessdata"));

        let tessdata_dir = tessdata_candidates.into_iter().find(|dir| {
            dir.join("tur.traineddata").exists() && dir.join("eng.traineddata").exists()
        });

        let tesseract_bin = detect_tesseract_binary(data_dir);
        Self {
            tessdata_dir,
            tesseract_bin,
            page_semaphore: Arc::new(Semaphore::new(OCR_PAGE_CONCURRENCY)),
        }
    }

    /// Construct an `OcrService` with Tesseract explicitly disabled (useful for deterministic
    /// Vision fallback testing or environments where portable binaries are absent).
    pub fn without_tesseract() -> Self {
        Self {
            tessdata_dir: None,
            tesseract_bin: None,
            page_semaphore: Arc::new(Semaphore::new(OCR_PAGE_CONCURRENCY)),
        }
    }

    pub fn has_tesseract(&self) -> bool {
        self.tesseract_bin.is_some() && self.tessdata_dir.is_some()
    }

    pub fn has_osd(&self) -> bool {
        self.tesseract_bin.is_some()
            && self
                .tessdata_dir
                .as_ref()
                .map(|d| d.join("osd.traineddata").exists())
                .unwrap_or(false)
    }

    pub fn is_gibberish(text: &str) -> bool {
        is_gibberish(text)
    }

    /// Pure-Rust digital PDF text extraction via `pdf-extract` + `lopdf`.
    pub fn extract_system_generated_pdf_text(&self, pdf_bytes: &[u8]) -> DigitalPdfExtractResult {
        let lopdf_doc = LoDocument::load_mem(pdf_bytes).ok();
        let lopdf_pages = lopdf_doc.as_ref().map(|d| d.get_pages().len()).unwrap_or(0);

        let pages_res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pdf_extract::extract_text_from_mem_by_pages(pdf_bytes)
                .or_else(|_| pdf_extract::extract_text_from_mem_by_pages_encrypted(pdf_bytes, ""))
        })) {
            Ok(res) => res.ok(),
            Err(_) => {
                tracing::warn!(
                    "pdf_extract panicked during per-page PDF extraction; falling back"
                );
                None
            }
        };

        match pages_res {
            Some(raw_pages) if !raw_pages.is_empty() => {
                let effective_len = if lopdf_pages > 0 {
                    lopdf_pages.min(raw_pages.len())
                } else {
                    raw_pages.len()
                };
                let mut formatted = String::new();
                for (idx, page_txt) in raw_pages.iter().take(effective_len).enumerate() {
                    formatted.push_str(&format!(
                        "\n--- Page {} ---\n{}\n",
                        idx + 1,
                        page_txt.trim()
                    ));
                }
                let trimmed = formatted.trim().to_string();
                let total_chars = trimmed.chars().count();
                DigitalPdfExtractResult {
                    extracted_text: trimmed,
                    page_count: lopdf_pages.max(effective_len).max(1),
                    total_chars,
                }
            }
            _ => {
                let single = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    pdf_extract::extract_text_from_mem(pdf_bytes)
                })) {
                    Ok(res) => res.unwrap_or_default().trim().to_string(),
                    Err(_) => {
                        tracing::warn!(
                            "pdf_extract panicked during single-pass PDF extraction; returning empty text"
                        );
                        String::new()
                    }
                };
                let formatted = if single.is_empty() {
                    String::new()
                } else {
                    format!("--- Page 1 ---\n{single}")
                };
                let total_chars = formatted.chars().count();
                DigitalPdfExtractResult {
                    extracted_text: formatted,
                    page_count: lopdf_pages.max(1),
                    total_chars,
                }
            }
        }
    }

    pub fn inspect_pdf_rotations(pdf_bytes: &[u8]) -> Result<(usize, BTreeMap<usize, i64>)> {
        let doc = LoDocument::load_mem(pdf_bytes).context("Failed parsing PDF structure")?;
        let pages = doc.get_pages();
        let mut map = BTreeMap::new();
        for (&page_num, &obj_id) in &pages {
            let angle = read_page_rotation(&doc, obj_id);
            map.insert(page_num as usize, angle);
        }
        Ok((pages.len(), map))
    }

    /// Losslessly rotates specified 1-based pages by `±90/+180/+270` degrees using `lopdf`
    /// without re-compressing or rasterizing vector content.
    pub fn rotate_pdf_pages_losslessly(
        pdf_bytes: &[u8],
        rotations: &HashMap<usize, i32>,
    ) -> Result<(Vec<u8>, usize, usize)> {
        let mut doc = LoDocument::load_mem(pdf_bytes).context("Failed loading PDF for rotation")?;
        let pages = doc.get_pages();
        let total_pages = pages.len();
        let mut applied_count = 0usize;

        for (&p_num, &delta) in rotations {
            let norm = delta.rem_euclid(360);
            if p_num >= 1 && p_num <= total_pages && matches!(norm, 90 | 180 | 270) {
                if let Some(&page_id) = pages.get(&(p_num as u32)) {
                    let current = read_page_rotation(&doc, page_id);
                    let next_angle = (current + norm as i64).rem_euclid(360);
                    if let Ok(dict) = doc.get_object_mut(page_id).and_then(|o| o.as_dict_mut()) {
                        dict.set("Rotate", Object::Integer(next_angle));
                        applied_count += 1;
                    }
                }
            }
        }

        if applied_count == 0 {
            anyhow::bail!("No valid page rotations within document range");
        }

        let mut out = Vec::with_capacity(pdf_bytes.len() + 4096);
        doc.save_to(&mut out)
            .context("Failed serializing rotated PDF")?;
        Ok((out, total_pages, applied_count))
    }

    /// Pure-Rust PDF thumbnail renderer (`900px` max edge PNGs via `hayro`).
    pub fn render_pdf_thumbnails(
        &self,
        pdf_bytes: &[u8],
        start_page: usize,
        end_page: usize,
    ) -> Result<(usize, Vec<PdfPageThumbnailDto>)> {
        let (lopdf_count, rot_map) = Self::inspect_pdf_rotations(pdf_bytes).unwrap_or_default();
        let pdf = Pdf::new(pdf_bytes.to_vec())
            .map_err(|e| anyhow::anyhow!("PDF syntax load failed: {e:?}"))?;
        let pages = pdf.pages();
        let total_pages = pages.len().max(lopdf_count);
        if total_pages == 0 {
            return Ok((0, Vec::new()));
        }

        let start = start_page.clamp(1, total_pages);
        let end = end_page.clamp(start, total_pages);
        let cache = RenderCache::new();
        let interp = InterpreterSettings::default();
        let rsettings = RenderSettings::default();
        let mut out = Vec::with_capacity(end - start + 1);

        for page_num in start..=end {
            if let Some(page) = pages.get(page_num - 1) {
                let (w, h) = page.render_dimensions();
                if !w.is_finite() || !h.is_finite() || w < 1e-4 || h < 1e-4 {
                    continue;
                }
                let max_dim = w.max(h).max(1.0);
                let max_scale_x = (8192.0_f32 / w) * (1.0 - f32::EPSILON);
                let max_scale_y = (8192.0_f32 / h) * (1.0 - f32::EPSILON);
                let thumb_scale = (900.0_f32 / max_dim)
                    .clamp(0.02, 1.0)
                    .min(max_scale_x)
                    .min(max_scale_y);
                let x_scale = thumb_scale
                    .max((1.001_f32 / w).min(max_scale_x))
                    .min(max_scale_x);
                let y_scale = thumb_scale
                    .max((1.001_f32 / h).min(max_scale_y))
                    .min(max_scale_y);
                let pixmap = render(
                    page,
                    &cache,
                    &interp,
                    &rsettings,
                    &PixmapSettings {
                        x_scale,
                        y_scale,
                        bg_color: WHITE,
                    },
                );
                let png_bytes = pixmap
                    .into_png()
                    .map_err(|e| anyhow::anyhow!("PNG encode failed: {e}"))?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
                let current_rot = rot_map.get(&page_num).copied().unwrap_or(0);
                out.push(PdfPageThumbnailDto {
                    page_number: page_num,
                    image_base64: format!("data:image/png;base64,{b64}"),
                    current_pdf_rotation: current_rot,
                });
            }
        }

        Ok((total_pages, out))
    }

    /// Pure-Rust PDF page renderer scaled to `PDF_MAX_RENDER_EDGE_PX` (`1650px`) for OCR.
    pub fn render_pdf_pages_for_ocr(
        pdf_bytes: &[u8],
        target_pages: &[usize],
    ) -> Result<BTreeMap<usize, Vec<u8>>> {
        let pdf = Pdf::new(pdf_bytes.to_vec())
            .map_err(|e| anyhow::anyhow!("PDF syntax load failed: {e:?}"))?;
        let pages = pdf.pages();
        let cache = RenderCache::new();
        let interp = InterpreterSettings::default();
        let rsettings = RenderSettings::default();
        let mut rendered = BTreeMap::new();

        for &p_num in target_pages {
            if p_num == 0 {
                continue;
            }
            if let Some(page) = pages.get(p_num - 1) {
                let (w, h) = page.render_dimensions();
                if !w.is_finite() || !h.is_finite() || w < 1e-4 || h < 1e-4 {
                    continue;
                }
                let max_dim = w.max(h).max(1.0);
                let max_scale_x = (8192.0_f32 / w) * (1.0 - f32::EPSILON);
                let max_scale_y = (8192.0_f32 / h) * (1.0 - f32::EPSILON);
                let scale = (PDF_MAX_RENDER_EDGE_PX / max_dim)
                    .clamp(0.02, 3.5)
                    .min(max_scale_x)
                    .min(max_scale_y);
                let x_scale = scale.max((1.001_f32 / w).min(max_scale_x)).min(max_scale_x);
                let y_scale = scale.max((1.001_f32 / h).min(max_scale_y)).min(max_scale_y);
                let pixmap = render(
                    page,
                    &cache,
                    &interp,
                    &rsettings,
                    &PixmapSettings {
                        x_scale,
                        y_scale,
                        bg_color: WHITE,
                    },
                );
                if let Ok(png_bytes) = pixmap.into_png() {
                    rendered.insert(p_num, png_bytes);
                }
            }
        }
        Ok(rendered)
    }

    pub fn detect_hybrid_stamp_or_signature_pages(
        pdf_bytes: &[u8],
        digital_map: &BTreeMap<usize, String>,
    ) -> BTreeMap<usize, usize> {
        if digital_map.is_empty() {
            return BTreeMap::new();
        }
        let Ok(doc) = LoDocument::load_mem(pdf_bytes) else {
            return BTreeMap::new();
        };
        Self::detect_hybrid_stamp_or_signature_pages_with_doc(&doc, digital_map)
    }

    fn detect_hybrid_stamp_or_signature_pages_with_doc(
        doc: &LoDocument,
        digital_map: &BTreeMap<usize, String>,
    ) -> BTreeMap<usize, usize> {
        if digital_map.is_empty() {
            return BTreeMap::new();
        }
        let pages = doc.get_pages();
        let page_count = pages.len();
        if page_count == 0 {
            return BTreeMap::new();
        }

        let mut entries: Vec<(usize, ObjectId)> = Vec::new();
        let mut obj_pages: HashMap<ObjectId, HashSet<usize>> = HashMap::new();

        for (&p_num_u32, &page_id) in &pages {
            let p_num = p_num_u32 as usize;
            for img_id in collect_page_image_xobjects(doc, page_id) {
                entries.push((p_num, img_id));
                obj_pages.entry(img_id).or_default().insert(p_num);
            }
        }

        let mut hybrid_pages = BTreeMap::new();
        for (p_num, obj_id) in entries {
            let Some(dig_text) = digital_map.get(&p_num) else {
                continue;
            };
            if dig_text.trim().is_empty() {
                continue;
            }
            let is_unique = page_count == 1
                || obj_pages
                    .get(&obj_id)
                    .map(|set| set.len() == 1)
                    .unwrap_or(true);
            if !is_unique {
                continue;
            }
            if page_count <= 12
                || p_num == 1
                || p_num == page_count
                || RE_SIG_CUE.is_match(dig_text)
            {
                *hybrid_pages.entry(p_num).or_insert(0) += 1;
            }
        }
        hybrid_pages
    }

    pub async fn process_pdf_with_ocr_fallback(
        &self,
        pdf_bytes: &[u8],
        only_pages: Option<&[usize]>,
        existing_extracted_text: Option<&str>,
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> ProcessPdfResult {
        self.process_pdf_with_filename(
            "document.pdf",
            pdf_bytes,
            only_pages,
            existing_extracted_text,
            vision,
            user_id,
            priority,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn process_pdf_with_filename(
        &self,
        filename: &str,
        pdf_bytes: &[u8],
        only_pages: Option<&[usize]>,
        existing_extracted_text: Option<&str>,
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> ProcessPdfResult {
        let target_set: Option<HashSet<usize>> =
            only_pages.map(|slice| slice.iter().copied().collect());
        let cached_blocks = existing_extracted_text
            .filter(|_| target_set.is_some())
            .map(parse_existing_page_blocks)
            .unwrap_or_default();
        let cached_page_nums: HashSet<usize> = cached_blocks.keys().copied().collect();

        // Consolidate `LoDocument::load_mem`, `pdf_extract`, and hybrid stamp/signature
        // detection into a single `spawn_blocking` pass over one shared `Arc<Vec<u8>>`
        // so the Tokio executor is never blocked and the PDF is only parsed once (SYN-032).
        let pdf_shared: Arc<Vec<u8>> = Arc::new(pdf_bytes.to_vec());
        let pdf_for_parse = Arc::clone(&pdf_shared);
        let target_set_for_parse = target_set.clone();

        struct PdfInitialParse {
            page_count: usize,
            fallback_text: String,
            digital_map: BTreeMap<usize, String>,
            hybrid_pages: BTreeMap<usize, usize>,
        }

        let parsed = tokio::task::spawn_blocking(move || {
            let lo_doc = LoDocument::load_mem(&pdf_for_parse).ok();
            let lopdf_count = lo_doc.as_ref().map(|d| d.get_pages().len()).unwrap_or(0);

            let raw_digital_pages =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    pdf_extract::extract_text_from_mem_by_pages(&pdf_for_parse).or_else(|_| {
                        pdf_extract::extract_text_from_mem_by_pages_encrypted(&pdf_for_parse, "")
                    })
                })) {
                    Ok(res) => res.unwrap_or_default(),
                    Err(_) => {
                        tracing::warn!(
                            "pdf_extract panicked during per-page PDF extraction; falling back to raster/OCR"
                        );
                        Vec::new()
                    }
                };

            let page_count = lopdf_count.max(raw_digital_pages.len());
            if page_count == 0 {
                let fallback_text =
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        pdf_extract::extract_text_from_mem(&pdf_for_parse)
                    })) {
                        Ok(res) => res.unwrap_or_default().trim().to_string(),
                        Err(_) => {
                            tracing::warn!(
                                "pdf_extract panicked during fallback PDF extraction; returning empty text"
                            );
                            String::new()
                        }
                    };
                return PdfInitialParse {
                    page_count: 0,
                    fallback_text,
                    digital_map: BTreeMap::new(),
                    hybrid_pages: BTreeMap::new(),
                };
            }

            let needs_processing = |p: usize| -> bool {
                match &target_set_for_parse {
                    None => true,
                    Some(ts) => ts.contains(&p) || !cached_page_nums.contains(&p),
                }
            };

            let mut digital_map: BTreeMap<usize, String> = BTreeMap::new();
            for p in 1..=page_count {
                if !needs_processing(p) {
                    continue;
                }
                if let Some(raw) = raw_digital_pages.get(p - 1) {
                    let t = raw.trim().to_string();
                    if !t.is_empty() && !is_gibberish(&t) {
                        digital_map.insert(p, t);
                    }
                }
            }

            let hybrid_pages = lo_doc
                .as_ref()
                .map(|doc| {
                    Self::detect_hybrid_stamp_or_signature_pages_with_doc(doc, &digital_map)
                })
                .unwrap_or_default();

            PdfInitialParse {
                page_count,
                fallback_text: String::new(),
                digital_map,
                hybrid_pages,
            }
        })
        .await
        .unwrap_or(PdfInitialParse {
            page_count: 0,
            fallback_text: String::new(),
            digital_map: BTreeMap::new(),
            hybrid_pages: BTreeMap::new(),
        });

        let page_count = parsed.page_count;
        if page_count == 0 {
            let fallback = parsed.fallback_text;
            let status = if !fallback.is_empty() && !Self::is_gibberish(&fallback) {
                "completed"
            } else {
                "failed"
            };
            let chars = fallback.chars().count();
            return ProcessPdfResult {
                extracted_text: fallback.clone(),
                original_text: fallback,
                ocr_text: String::new(),
                ocr_status: status.to_string(),
                total_chars: chars,
                page_count: 0,
                blank_pages: Vec::new(),
                rotated_pages: Vec::new(),
                needs_manual_rotation: false,
                duplex_artifact_detected: false,
                anomaly_category: None,
                anomaly_severity: None,
                anomaly_reason: None,
                cancelled: false,
            };
        }

        let needs_processing = |p: usize| -> bool {
            match &target_set {
                None => true,
                Some(ts) => ts.contains(&p) || !cached_blocks.contains_key(&p),
            }
        };

        let digital_map = parsed.digital_map;
        let hybrid_pages = parsed.hybrid_pages;

        let mut pages_needing_ocr: Vec<usize> = Vec::new();
        for p in 1..=page_count {
            if !needs_processing(p) {
                continue;
            }
            if !digital_map.contains_key(&p) || hybrid_pages.contains_key(&p) {
                pages_needing_ocr.push(p);
            }
        }

        let vision_ready = match vision {
            Some(v) => v.is_vision_available(user_id).await,
            None => false,
        };

        let mut ocr_outcomes: HashMap<usize, PageOcrOutcome> = HashMap::new();
        if !pages_needing_ocr.is_empty() && (self.has_tesseract() || vision_ready) {
            let pdf_for_render = Arc::clone(&pdf_shared);
            let pages_clone = pages_needing_ocr.clone();
            let rendered_pngs = tokio::task::spawn_blocking(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Self::render_pdf_pages_for_ocr(&pdf_for_render, &pages_clone)
                        .unwrap_or_default()
                }))
                .unwrap_or_else(|_| {
                    tracing::warn!("hayro PDF rasterization panicked; returning empty pages");
                    BTreeMap::new()
                })
            })
            .await
            .unwrap_or_default();

            let mut handles = Vec::new();
            for (p_num, png_bytes) in rendered_pngs {
                let svc = self.clone();
                let vision_opt = vision.cloned();
                let uid_opt = user_id.map(str::to_string);
                let is_scanned_page = !digital_map.contains_key(&p_num);
                handles.push(tokio::spawn(async move {
                    let res = svc
                        .ocr_image_with_vision_fallback(
                            &png_bytes,
                            90_000,
                            is_scanned_page,
                            vision_opt.as_ref(),
                            uid_opt.as_deref(),
                            priority,
                        )
                        .await;
                    (p_num, res)
                }));
            }
            for h in handles {
                if let Ok((p_num, out)) = h.await {
                    ocr_outcomes.insert(p_num, out);
                }
            }
        }

        let mut full_blocks = Vec::with_capacity(page_count);
        let mut orig_parts = Vec::new();
        let mut ocr_parts = Vec::new();
        let mut blank_pages = Vec::new();
        let mut rotated_pages = Vec::new();

        for p_num in 1..=page_count {
            if let Some(ref ts) = target_set {
                if !ts.contains(&p_num) {
                    if let Some(cached) = cached_blocks.get(&p_num) {
                        full_blocks.push(cached.raw_block.clone());
                        if cached.is_ocr {
                            ocr_parts.push(cached.body.clone());
                        } else if !cached.is_blank {
                            orig_parts.push(cached.body.clone());
                        }
                        if cached.is_blank {
                            blank_pages.push(p_num);
                        }
                        continue;
                    }
                }
            }

            if let Some(dig_text) = digital_map.get(&p_num) {
                let mut block = format!("\n--- Page {p_num} ---\n{dig_text}\n");
                if let Some(&img_count) = hybrid_pages.get(&p_num) {
                    if let Some(ocr_res) = ocr_outcomes.get(&p_num) {
                        if ocr_res.suggested_rotation > 0 {
                            rotated_pages.push(RotatedPageHint {
                                page: p_num,
                                angle: ocr_res.suggested_rotation,
                            });
                        }
                        let raw_ocr = ocr_res.text.trim();
                        if !raw_ocr.is_empty() {
                            block.push_str(&format!(
                                "\n[Embedded Stamp / Signature / Visual Image OCR ({img_count} embedded image block(s) on Page {p_num})]:\n{raw_ocr}\n"
                            ));
                            ocr_parts.push(raw_ocr.to_string());
                        } else {
                            block.push_str(&format!(
                                "\n[Embedded Stamp / Signature / Visual Image Present ({img_count} embedded image block(s) on Page {p_num})]\n"
                            ));
                        }
                    } else {
                        block.push_str(&format!(
                            "\n[Embedded Stamp / Signature / Visual Image Present ({img_count} embedded image block(s) on Page {p_num})]\n"
                        ));
                    }
                }
                orig_parts.push(dig_text.clone());
                full_blocks.push(block);
            } else if let Some(ocr_res) = ocr_outcomes.get(&p_num) {
                if ocr_res.suggested_rotation > 0 {
                    rotated_pages.push(RotatedPageHint {
                        page: p_num,
                        angle: ocr_res.suggested_rotation,
                    });
                }
                if ocr_res.is_blank || ocr_res.text.trim().is_empty() {
                    blank_pages.push(p_num);
                    full_blocks.push(format!(
                        "\n--- Page {p_num} (Blank / No text detected) ---\n"
                    ));
                } else {
                    let t = ocr_res.text.trim();
                    ocr_parts.push(t.to_string());
                    full_blocks.push(format!("\n--- Page {p_num} (OCR) ---\n{t}\n"));
                }
            } else {
                blank_pages.push(p_num);
                full_blocks.push(format!(
                    "\n--- Page {p_num} (Blank / No text detected) ---\n"
                ));
            }
        }

        let extracted_text = full_blocks.join("").trim().to_string();
        let original_text = orig_parts.join("\n\n");
        let ocr_text = ocr_parts.join("\n\n");
        let total_chars = extracted_text.chars().count();
        let is_empty_doc = total_chars == 0 || blank_pages.len() == page_count;

        let duplex_artifact_detected = detect_alternating_duplex(&rotated_pages);
        let eval = evaluate_attachment_anomaly(
            filename,
            pdf_bytes.len() as i64,
            Some(page_count as i64),
            Some(&extracted_text),
            Some(total_chars as i64),
            &rotated_pages,
            duplex_artifact_detected,
        );

        let ocr_status = if is_empty_doc {
            "failed"
        } else {
            "completed"
        };

        let any_cancelled = ocr_outcomes.values().any(|o| o.cancelled);

        ProcessPdfResult {
            extracted_text,
            original_text,
            ocr_text,
            ocr_status: ocr_status.to_string(),
            total_chars,
            page_count,
            blank_pages,
            needs_manual_rotation: !rotated_pages.is_empty(),
            rotated_pages,
            duplex_artifact_detected,
            anomaly_category: eval.category,
            anomaly_severity: eval.severity,
            anomaly_reason: eval.reason,
            cancelled: any_cancelled,
        }
    }

    pub async fn process_tiff_bytes(
        &self,
        tiff_bytes: &[u8],
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> ProcessPdfResult {
        let raw_tiff = tiff_bytes.to_vec();
        let frames = tokio::task::spawn_blocking(move || decode_tiff_frames_to_png(&raw_tiff))
            .await
            .unwrap_or_default();
        if frames.is_empty() {
            return ProcessPdfResult {
                extracted_text: String::new(),
                original_text: String::new(),
                ocr_text: String::new(),
                ocr_status: "failed".to_string(),
                total_chars: 0,
                page_count: 1,
                blank_pages: vec![1],
                rotated_pages: Vec::new(),
                needs_manual_rotation: false,
                duplex_artifact_detected: false,
                anomaly_category: None,
                anomaly_severity: None,
                anomaly_reason: None,
                cancelled: false,
            };
        }

        let page_count = frames.len();
        let mut blocks = Vec::with_capacity(page_count);
        let mut ocr_parts = Vec::new();
        let mut blank_pages = Vec::new();
        let mut rotated_pages = Vec::new();
        let mut any_cancelled = false;

        for (idx, png_buf) in frames.into_iter().enumerate() {
            let p_num = idx + 1;
            let res = self
                .ocr_image_with_vision_fallback(&png_buf, 90_000, true, vision, user_id, priority)
                .await;
            if res.cancelled {
                any_cancelled = true;
                break;
            }
            if res.suggested_rotation > 0 {
                rotated_pages.push(RotatedPageHint {
                    page: p_num,
                    angle: res.suggested_rotation,
                });
            }
            if res.is_blank || res.text.trim().is_empty() {
                blank_pages.push(p_num);
                blocks.push(format!(
                    "\n--- Page {p_num} (Blank / No text detected) ---\n"
                ));
            } else {
                let t = res.text.trim();
                ocr_parts.push(t.to_string());
                blocks.push(format!("\n--- Page {p_num} (OCR) ---\n{t}\n"));
            }
        }

        let extracted_text = blocks.join("").trim().to_string();
        let total_chars = extracted_text.chars().count();
        let is_garbled = !ocr_parts.is_empty() && Self::is_gibberish(&extracted_text);
        let ocr_status = if ocr_parts.is_empty() {
            "failed"
        } else {
            "completed"
        };
        let (anomaly_category, anomaly_severity, anomaly_reason) =
            build_ocr_anomaly_metadata(&rotated_pages, is_garbled);

        ProcessPdfResult {
            extracted_text,
            original_text: String::new(),
            ocr_text: ocr_parts.join("\n\n"),
            ocr_status: ocr_status.to_string(),
            total_chars,
            page_count,
            blank_pages,
            needs_manual_rotation: !rotated_pages.is_empty(),
            rotated_pages,
            duplex_artifact_detected: false,
            anomaly_category,
            anomaly_severity,
            anomaly_reason,
            cancelled: any_cancelled,
        }
    }

    pub async fn process_single_image_bytes(
        &self,
        img_bytes: &[u8],
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> ProcessPdfResult {
        let res = self
            .ocr_image_with_vision_fallback(img_bytes, 90_000, true, vision, user_id, priority)
            .await;
        let cancelled = res.cancelled;
        let mut rotated_pages = Vec::new();
        if res.suggested_rotation > 0 {
            rotated_pages.push(RotatedPageHint {
                page: 1,
                angle: res.suggested_rotation,
            });
        }
        let trimmed = res.text.trim().to_string();
        let chars = trimmed.chars().count();
        let is_garbled = !res.is_blank && !trimmed.is_empty() && Self::is_gibberish(&trimmed);
        let status = if res.is_blank || trimmed.is_empty() {
            "failed"
        } else {
            "completed"
        };
        let (anomaly_category, anomaly_severity, anomaly_reason) =
            build_ocr_anomaly_metadata(&rotated_pages, is_garbled);

        ProcessPdfResult {
            extracted_text: trimmed.clone(),
            original_text: String::new(),
            ocr_text: trimmed,
            ocr_status: status.to_string(),
            total_chars: chars,
            page_count: 1,
            blank_pages: if res.is_blank { vec![1] } else { Vec::new() },
            needs_manual_rotation: !rotated_pages.is_empty(),
            rotated_pages,
            duplex_artifact_detected: false,
            anomaly_category,
            anomaly_severity,
            anomaly_reason,
            cancelled,
        }
    }

    pub async fn ocr_image_bytes(&self, image_bytes: &[u8], timeout_ms: u64) -> PageOcrOutcome {
        self.ocr_image_with_vision_fallback(
            image_bytes,
            timeout_ms,
            true,
            None,
            None,
            TaskPriority::Normal,
        )
        .await
    }

    pub async fn ocr_image_with_vision_fallback(
        &self,
        image_bytes: &[u8],
        timeout_ms: u64,
        trigger_on_empty: bool,
        vision: Option<&Arc<dyn VisionOcrProvider>>,
        user_id: Option<&str>,
        priority: TaskPriority,
    ) -> PageOcrOutcome {
        let _permit = self.page_semaphore.acquire().await.ok();

        let raw_vec = image_bytes.to_vec();
        let prepare_tmp_for_tesseract = self.has_tesseract() && self.tesseract_bin.is_some();
        // Decode image ONCE inside `spawn_blocking` for both ink-density check and margin
        // trimming, and perform temp PNG disk write in the same blocking pass (SYN-035).
        let prep = tokio::task::spawn_blocking(move || {
            let trimmed_png = match image::load_from_memory(&raw_vec) {
                Ok(img) => {
                    if calculate_ink_density_from_image(&img) < 0.001 {
                        return None;
                    }
                    trim_image_margins_from_image(img, &raw_vec)
                }
                Err(_) => raw_vec,
            };

            let tmp_file = if prepare_tmp_for_tesseract {
                match tempfile::Builder::new().suffix(".png").tempfile() {
                    Ok(tmp) => {
                        if std::fs::write(tmp.path(), &trimmed_png).is_ok() {
                            Some(tmp)
                        } else {
                            None
                        }
                    }
                    Err(_) => None,
                }
            } else {
                None
            };

            Some((trimmed_png, tmp_file))
        })
        .await
        .ok()
        .flatten();

        let Some((trimmed_png, tmp_file_opt)) = prep else {
            return PageOcrOutcome {
                text: String::new(),
                is_blank: true,
                suggested_rotation: 0,
                cancelled: false,
            };
        };

        let mut tess_text = String::new();
        let mut suggested_rotation = 0;

        if self.has_tesseract() {
            if let (Some(ref tess_bin), Some(tmp_file)) = (&self.tesseract_bin, tmp_file_opt) {
                let img_path = tmp_file.path().to_path_buf();
                let ocr_fut = run_tesseract_cli(
                    tess_bin,
                    self.tessdata_dir.as_deref(),
                    &img_path,
                    timeout_ms,
                );
                let osd_fut = run_tesseract_osd(tess_bin, self.tessdata_dir.as_deref(), &img_path);
                let (t, r) = tokio::join!(ocr_fut, osd_fut);
                tess_text = t;
                suggested_rotation = r;
                // Drop `tmp_file` after Tesseract finishes to clean up the temporary PNG.
                drop(tmp_file);
            }
        }

        let tess_trimmed = tess_text.trim();
        let should_fallback = !self.has_tesseract()
            || (trigger_on_empty && tess_trimmed.is_empty())
            || (!tess_trimmed.is_empty() && Self::is_gibberish(tess_trimmed));

        if should_fallback {
            if let Some(vision_provider) = vision {
                if vision_provider.is_vision_available(user_id).await {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&trimmed_png);
                    match vision_provider
                        .extract_text_from_png(&b64, user_id, priority)
                        .await
                    {
                        Ok(Some(v_text)) => {
                            let v_clean = v_text.trim().to_string();
                            if !v_clean.is_empty() {
                                return PageOcrOutcome {
                                    text: v_clean,
                                    is_blank: false,
                                    suggested_rotation,
                                    cancelled: false,
                                };
                            }
                        }
                        Ok(None) => {
                            // Vision returned [BLANK PAGE]
                            if tess_trimmed.is_empty() {
                                return PageOcrOutcome {
                                    text: String::new(),
                                    is_blank: true,
                                    suggested_rotation,
                                    cancelled: false,
                                };
                            }
                        }
                        Err(e) => {
                            if e.downcast_ref::<crate::services::ai_queue::QueueTaskError>()
                                .is_some_and(|qe| {
                                    matches!(
                                        qe,
                                        crate::services::ai_queue::QueueTaskError::Cancelled(_)
                                    )
                                })
                            {
                                return PageOcrOutcome {
                                    text: String::new(),
                                    is_blank: true,
                                    suggested_rotation,
                                    cancelled: true,
                                };
                            }
                            tracing::warn!(error = %e, "Vision OCR fallback failed; keeping Tesseract result");
                        }
                    }
                }
            }
        }

        PageOcrOutcome {
            is_blank: tess_trimmed.is_empty(),
            text: tess_text,
            suggested_rotation,
            cancelled: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PageOcrOutcome {
    pub text: String,
    pub is_blank: bool,
    pub suggested_rotation: i32,
    pub cancelled: bool,
}

fn detect_alternating_duplex(rotated_pages: &[RotatedPageHint]) -> bool {
    let upside_down: Vec<usize> = rotated_pages
        .iter()
        .filter(|h| h.angle == 180)
        .map(|h| h.page)
        .collect();
    if upside_down.len() < 2 {
        return false;
    }
    let all_even = upside_down.iter().all(|p| p % 2 == 0);
    let all_odd = upside_down.iter().all(|p| p % 2 == 1);
    all_even || all_odd
}

pub fn evaluate_attachment_anomaly(
    filename: &str,
    byte_size: i64,
    page_count: Option<i64>,
    extracted_text: Option<&str>,
    extracted_text_chars: Option<i64>,
    rotated_pages: &[RotatedPageHint],
    duplex_artifact_detected: bool,
) -> AnomalyEvaluation {
    let byte_size = byte_size.max(0) as usize;
    let pages = page_count.unwrap_or(1).max(1) as usize;
    let text = extracted_text.unwrap_or("").trim();
    let chars = extracted_text_chars
        .map(|c| c.max(0) as usize)
        .unwrap_or_else(|| text.chars().count());

    // Vector 0: Sideways / Upside-down pages
    if !rotated_pages.is_empty() {
        let pages_list = rotated_pages
            .iter()
            .map(|p| format!("Page {} ({}°)", p.page, p.angle))
            .collect::<Vec<_>>()
            .join(", ");
        return AnomalyEvaluation::flagged(
            "NEEDS_MANUAL_ROTATION",
            "WARNING",
            format!("{pages_list} appear sideways or upside-down — manual rotation required"),
        );
    }

    // Vector 1: Duplex ADF scanner artifact
    if duplex_artifact_detected {
        return AnomalyEvaluation::flagged(
            "ALTERNATING_DUPLEX_ROTATION",
            "WARNING",
            "Duplex ADF scanner artifact: Alternating page orientations detected causing text omission"
                .to_string(),
        );
    }

    // Vector 2: CID Font Corruption
    let cid_count = RE_CID.find_iter(text).count();
    let replacement_count = text.chars().filter(|&c| c == '\u{FFFD}').count();
    let text_len = text.chars().count();
    if cid_count > 10
        || (text_len > 50
            && ((cid_count + replacement_count) as f64) / (text_len as f64) > 0.05)
    {
        return AnomalyEvaluation::flagged(
            "CID_FONT_CORRUPTION",
            "CRITICAL",
            format!(
                "Corrupted ToUnicode font mapping: {cid_count} unmapped CID glyphs and {replacement_count} replacement characters detected"
            ),
        );
    }

    // Vector 4: CamScanner / Mobile Scanner Watermark Only
    if RE_WATERMARK.is_match(text) && RE_WATERMARK.replace_all(text, "").trim().chars().count() < 50
    {
        return AnomalyEvaluation::flagged(
            "CAMSCANNER_WATERMARK_ONLY",
            "WARNING",
            "Mobile scanner watermark captured but substantive document page content was unextracted"
                .to_string(),
        );
    }

    // Vector 5: Tabular Scan Unextracted
    if RE_FIN_FILENAME.is_match(filename)
        && byte_size >= 300 * 1024
        && chars < 450
        && (RE_ESIG.is_match(text) || chars < 150)
    {
        return AnomalyEvaluation::flagged(
            "TABULAR_SCAN_UNEXTRACTED",
            "CRITICAL",
            "Financial or tabular document unextracted: Scan contains high-res raster data but little text parsed"
                .to_string(),
        );
    }

    // Vector 6: Zero Text Ink Detected
    if byte_size >= 150 * 1024 && chars == 0 {
        let kb = (byte_size as f64 / 1024.0).round() as usize;
        return AnomalyEvaluation::flagged(
            "ZERO_TEXT_INK_DETECTED",
            "CRITICAL",
            format!(
                "Document size is {kb} KB ({pages} pages) but extracted 0 characters of text"
            ),
        );
    }

    // Vector 7: Extreme Size-to-Text Disparity (5 MB+)
    if byte_size >= 5 * 1024 * 1024 && chars < 1500 {
        let mb = (byte_size as f64) / (1024.0 * 1024.0);
        let ratio = ((byte_size as f64) / (chars.max(1) as f64)).round() as usize;
        return AnomalyEvaluation::flagged(
            "EXTREME_SIZE_TEXT_DISPARITY",
            "CRITICAL",
            format!(
                "Extreme file size ({mb:.1} MB) with only {chars} characters (Ratio: {ratio} bytes/char)"
            ),
        );
    }

    // Vector 8: Ultra Low Text Extraction (500 KB+, <30 chars)
    if byte_size >= 500 * 1024 && chars < 30 {
        let kb = (byte_size as f64 / 1024.0).round() as usize;
        return AnomalyEvaluation::flagged(
            "ULTRA_LOW_TEXT_EXTRACTION",
            "CRITICAL",
            format!("Large file ({kb} KB) with virtually no text yield ({chars} chars)"),
        );
    }

    // Vector 9: High Size-to-Text Disparity (1 MB+, <1000 chars)
    if byte_size >= 1024 * 1024 && chars < 1000 {
        let mb = (byte_size as f64) / (1024.0 * 1024.0);
        let ratio = ((byte_size as f64) / (chars.max(1) as f64)).round() as usize;
        return AnomalyEvaluation::flagged(
            "HIGH_SIZE_TEXT_DISPARITY",
            "WARNING",
            format!(
                "High file size ({mb:.1} MB) with only {chars} characters (Ratio: {ratio} bytes/char)"
            ),
        );
    }

    // Vector 10: Sparse Multipage Scan
    if pages >= 3 && (chars as f64) / (pages as f64) < 80.0 {
        let avg = ((chars as f64) / (pages as f64)).round() as usize;
        return AnomalyEvaluation::flagged(
            "SPARSE_MULTIPAGE_SCAN",
            "WARNING",
            format!(
                "Multi-page document ({pages} pages) has sparse extraction averaging only {avg} chars/page"
            ),
        );
    }

    // Vector 11: OCR Garbled Noise
    if (80..=1200).contains(&chars) && text_len > 0 {
        let alnum_count = text
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "çğıöşüÇĞİÖŞÜ".contains(*c))
            .count();
        let alpha_ratio = (alnum_count as f64) / (text_len as f64);
        let noise_symbols = text
            .chars()
            .filter(|c| "|»§—®~^<>_{}\\".contains(*c))
            .count();
        if alpha_ratio < 0.45 || (noise_symbols as f64) / (text_len as f64) > 0.12 {
            let pct = (alpha_ratio * 100.0).round() as usize;
            return AnomalyEvaluation::flagged(
                "OCR_GARBLED_NOISE",
                "WARNING",
                format!(
                    "High OCR noise: Alphanumeric ratio is {pct}% with {noise_symbols} irregular noise symbols"
                ),
            );
        }
    }

    AnomalyEvaluation::clean()
}

fn detect_tesseract_binary(data_dir: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(env_bin) = std::env::var("TESSERACT_PATH") {
        if !env_bin.trim().is_empty() {
            candidates.push(PathBuf::from(env_bin.trim()));
        }
    }
    #[cfg(windows)]
    {
        candidates.push(data_dir.join("bin/tesseract.exe"));
        candidates.push(PathBuf::from(
            r"C:\Program Files\Tesseract-OCR\tesseract.exe",
        ));
        candidates.push(PathBuf::from(
            r"C:\Program Files (x86)\Tesseract-OCR\tesseract.exe",
        ));
    }
    #[cfg(not(windows))]
    {
        let _ = data_dir;
        candidates.push(PathBuf::from("/usr/bin/tesseract"));
        candidates.push(PathBuf::from("/usr/local/bin/tesseract"));
    }

    for cand in candidates {
        if cand.is_file() {
            return Some(cand);
        }
    }

    let bin_name = if cfg!(windows) {
        "tesseract.exe"
    } else {
        "tesseract"
    };
    if std::process::Command::new(bin_name)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return Some(PathBuf::from(bin_name));
    }
    None
}

async fn run_tesseract_cli(
    tess_bin: &Path,
    tessdata_dir: Option<&Path>,
    img_path: &Path,
    timeout_ms: u64,
) -> String {
    let mut cmd = Command::new(tess_bin);
    cmd.arg(img_path).arg("stdout");
    if let Some(td) = tessdata_dir {
        cmd.arg("--tessdata-dir").arg(td);
    }
    cmd.arg("-l")
        .arg("tur+eng")
        .arg("--oem")
        .arg("1")
        .env("OMP_THREAD_LIMIT", "1")
        .kill_on_drop(true);

    match tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
        _ => String::new(),
    }
}

async fn run_tesseract_osd(tess_bin: &Path, tessdata_dir: Option<&Path>, img_path: &Path) -> i32 {
    let Some(td) = tessdata_dir else {
        return 0;
    };
    if !td.join("osd.traineddata").exists() {
        return 0;
    }

    let mut cmd = Command::new(tess_bin);
    cmd.arg(img_path)
        .arg("stdout")
        .arg("--psm")
        .arg("0")
        .arg("--tessdata-dir")
        .arg(td)
        .env("OMP_THREAD_LIMIT", "1")
        .kill_on_drop(true);

    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_millis(6000), cmd.output()).await else {
        return 0;
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let rotate: i32 = RE_TESS_ROTATE
        .captures(&text)
        .and_then(|c| c.get(1)?.as_str().parse::<i32>().ok())
        .map(|v| v.rem_euclid(360))
        .unwrap_or(0);
    let conf: f64 = RE_TESS_CONF
        .captures(&text)
        .and_then(|c| c.get(1)?.as_str().parse().ok())
        .unwrap_or(0.0);

    if matches!(rotate, 90 | 180 | 270) && conf >= 0.3 {
        rotate
    } else {
        0
    }
}

fn build_ocr_anomaly_metadata(
    rotated_pages: &[RotatedPageHint],
    is_garbled: bool,
) -> (Option<String>, Option<String>, Option<String>) {
    if !rotated_pages.is_empty() {
        let pages_list = rotated_pages
            .iter()
            .map(|p| format!("Page {} ({}°)", p.page, p.angle))
            .collect::<Vec<_>>()
            .join(", ");
        (
            Some("NEEDS_MANUAL_ROTATION".to_string()),
            Some("WARNING".to_string()),
            Some(format!(
                "{pages_list} appear sideways or upside-down — manual rotation required"
            )),
        )
    } else if is_garbled {
        (
            Some("OCR_GARBLED_NOISE".to_string()),
            Some("WARNING".to_string()),
            Some("OCR output appears garbled or unreadable — manual review required".to_string()),
        )
    } else {
        (None, None, None)
    }
}

pub fn calculate_ink_density(img_bytes: &[u8]) -> f64 {
    let Ok(img) = image::load_from_memory(img_bytes) else {
        return 1.0;
    };
    calculate_ink_density_from_image(&img)
}

fn calculate_ink_density_from_image(img: &DynamicImage) -> f64 {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return 1.0;
    }
    let sample_w = w.min(400);
    let sample_h = (((h as f64 / w as f64) * sample_w as f64).round() as u32).max(1);
    let resized = img
        .resize_exact(sample_w, sample_h, image::imageops::FilterType::Triangle)
        .to_rgba8();

    let mut dark = 0usize;
    let total = (sample_w as usize) * (sample_h as usize);
    for px in resized.pixels() {
        let [r, g, b, a] = px.0;
        if a > 50 {
            let lum = 0.299 * (r as f64) + 0.587 * (g as f64) + 0.114 * (b as f64);
            if lum < 200.0 {
                dark += 1;
            }
        }
    }
    (dark as f64) / (total.max(1) as f64)
}

pub fn trim_image_margins(img_bytes: &[u8]) -> Vec<u8> {
    let Ok(img) = image::load_from_memory(img_bytes) else {
        return img_bytes.to_vec();
    };
    trim_image_margins_from_image(img, img_bytes)
}

fn trim_image_margins_from_image(img: DynamicImage, raw_bytes: &[u8]) -> Vec<u8> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return raw_bytes.to_vec();
    }
    let max_edge = w.max(h);
    let working: DynamicImage = if max_edge > 1800 {
        let scale = 1800.0 / (max_edge as f64);
        let nw = ((w as f64 * scale).round() as u32).max(1);
        let nh = ((h as f64 * scale).round() as u32).max(1);
        img.resize_exact(nw, nh, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };

    let rgba = working.to_rgba8();
    let (ww, wh) = rgba.dimensions();
    let mut min_x = ww;
    let mut min_y = wh;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        if a > 50 && (r < 245 || g < 245 || b < 245) {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }

    let should_crop = (min_x > 20
        || min_y > 20
        || ww.saturating_sub(max_x) > 20
        || wh.saturating_sub(max_y) > 20)
        && max_x > min_x + 50
        && max_y > min_y + 50;

    let final_img = if should_crop {
        let cw = (max_x - min_x + 1).max(1);
        let ch = (max_y - min_y + 1).max(1);
        working.crop_imm(min_x, min_y, cw, ch)
    } else if max_edge > 1800 {
        working
    } else {
        return raw_bytes.to_vec();
    };

    let mut out = Cursor::new(Vec::new());
    if final_img.write_to(&mut out, ImageFormat::Png).is_ok() {
        out.into_inner()
    } else {
        raw_bytes.to_vec()
    }
}

pub fn is_gibberish(text: &str) -> bool {
    let clean = text.trim();
    if clean.chars().count() < 20 {
        return true;
    }
    let total_chars = clean.chars().count();
    let alnum = clean.chars().filter(|c| c.is_alphanumeric()).count();
    if (alnum as f64) / (total_chars as f64) < 0.30 {
        return true;
    }

    let tokens: Vec<&str> = clean.split_whitespace().collect();
    if tokens.len() >= 10 {
        let valid_words = tokens
            .iter()
            .filter(|t| {
                t.chars().count() >= 3
                    && t.chars()
                        .all(|c| c.is_ascii_alphabetic() || "çğıöşüÇĞİÖŞÜ".contains(c))
            })
            .count();
        let short_tokens = tokens.iter().filter(|t| t.chars().count() <= 2).count();
        let valid_ratio = (valid_words as f64) / (tokens.len() as f64);
        let short_ratio = (short_tokens as f64) / (tokens.len() as f64);

        let letters = clean
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "çğıöşüÇĞİÖŞÜ".contains(*c))
            .count();
        let symbols = clean
            .chars()
            .filter(|c| {
                !c.is_whitespace() && !c.is_ascii_alphanumeric() && !"çğıöşüÇĞİÖŞÜ".contains(*c)
            })
            .count();
        let sym_ratio = if letters > 0 {
            (symbols as f64) / (letters as f64)
        } else {
            0.0
        };

        let kw_hits = RE_GIBBERISH_KW.find_iter(clean).count();
        if kw_hits < 2 {
            if short_ratio > 0.50 && valid_ratio < 0.25 {
                return true;
            }
            if sym_ratio > 0.18 && valid_ratio < 0.30 {
                return true;
            }
        }
    }
    false
}

fn read_page_rotation(doc: &LoDocument, page_id: ObjectId) -> i64 {
    let mut cur_id = Some(page_id);
    let mut visited = 0;
    while let Some(id) = cur_id {
        if visited > 16 {
            break;
        }
        visited += 1;
        let Ok(dict) = doc.get_object(id).and_then(|o| o.as_dict()) else {
            break;
        };
        if let Ok(rot_obj) = dict.get(b"Rotate") {
            if let Ok(val) = rot_obj.as_i64() {
                return ((val % 360) + 360) % 360;
            }
            if let Ok(r_id) = rot_obj.as_reference() {
                if let Ok(val) = doc.get_object(r_id).and_then(|o| o.as_i64()) {
                    return ((val % 360) + 360) % 360;
                }
            }
        }
        cur_id = dict.get(b"Parent").ok().and_then(|p| p.as_reference().ok());
    }
    0
}

fn collect_page_image_xobjects(doc: &LoDocument, page_id: ObjectId) -> Vec<ObjectId> {
    let mut found = Vec::new();
    let Ok(page_dict) = doc.get_object(page_id).and_then(|o| o.as_dict()) else {
        return found;
    };
    let res_dict_opt = page_dict.get(b"Resources").ok().and_then(|res_obj| {
        if let Ok(id) = res_obj.as_reference() {
            doc.get_object(id).and_then(|o| o.as_dict()).ok()
        } else {
            res_obj.as_dict().ok()
        }
    });
    let Some(res_dict) = res_dict_opt else {
        return found;
    };
    let xobj_dict_opt = res_dict.get(b"XObject").ok().and_then(|xo| {
        if let Ok(id) = xo.as_reference() {
            doc.get_object(id).and_then(|o| o.as_dict()).ok()
        } else {
            xo.as_dict().ok()
        }
    });
    let Some(xobj_dict) = xobj_dict_opt else {
        return found;
    };

    for (_name, obj_ref) in xobj_dict.iter() {
        let Ok(target_id) = obj_ref.as_reference() else {
            continue;
        };
        let Ok(stream) = doc.get_object(target_id).and_then(|o| o.as_stream()) else {
            continue;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|s| s.as_name().ok());
        if subtype == Some(b"Image") {
            let w = stream
                .dict
                .get(b"Width")
                .ok()
                .and_then(|v| v.as_i64().ok())
                .unwrap_or(0);
            let h = stream
                .dict
                .get(b"Height")
                .ok()
                .and_then(|v| v.as_i64().ok())
                .unwrap_or(0);
            if w >= 80 && h >= 40 {
                found.push(target_id);
            }
        }
    }
    found
}

struct CachedPageBlock {
    raw_block: String,
    body: String,
    is_ocr: bool,
    is_blank: bool,
}

fn parse_existing_page_blocks(existing: &str) -> HashMap<usize, CachedPageBlock> {
    let mut map = HashMap::new();
    let matches: Vec<_> = RE_PAGE_HEADER.captures_iter(existing).collect();
    let positions: Vec<_> = RE_PAGE_HEADER.find_iter(existing).collect();

    for idx in 0..positions.len() {
        let m = &positions[idx];
        let cap = &matches[idx];
        let p_num: usize = match cap.get(1).and_then(|g| g.as_str().parse().ok()) {
            Some(n) => n,
            None => continue,
        };
        let tag = cap.get(2).map(|g| g.as_str()).unwrap_or("");
        let next_start = positions
            .get(idx + 1)
            .map(|nm| nm.start())
            .unwrap_or(existing.len());
        let raw_block = format!("\n{}\n", existing[m.start()..next_start].trim());
        let body = existing[m.end()..next_start].trim().to_string();
        map.insert(
            p_num,
            CachedPageBlock {
                raw_block,
                body,
                is_ocr: tag.to_lowercase().contains("ocr"),
                is_blank: tag.to_lowercase().contains("blank / no text"),
            },
        );
    }
    map
}

pub(crate) fn merge_unrotated_page_blocks(
    user_edited: &str,
    fresh_extracted: &str,
    re_ocr_pages: &[usize],
    page_count: usize,
) -> Option<String> {
    let re_ocr_set: HashSet<usize> = re_ocr_pages.iter().copied().collect();
    if page_count > 0 && (1..=page_count).all(|p| re_ocr_set.contains(&p)) {
        return None;
    }
    let edited_blocks = parse_existing_page_blocks(user_edited);
    let fresh_blocks = parse_existing_page_blocks(fresh_extracted);
    if !edited_blocks.is_empty() && !fresh_blocks.is_empty() {
        let has_unrotated_edit = (1..=page_count)
            .any(|p| !re_ocr_set.contains(&p) && edited_blocks.contains_key(&p));
        if !has_unrotated_edit {
            return None;
        }
        let mut parts = Vec::with_capacity(page_count);
        for p in 1..=page_count {
            if !re_ocr_set.contains(&p) {
                if let Some(eb) = edited_blocks.get(&p) {
                    parts.push(eb.raw_block.clone());
                    continue;
                }
            }
            if let Some(fb) = fresh_blocks.get(&p) {
                parts.push(fb.raw_block.clone());
            }
        }
        let merged = parts.join("").trim().to_string();
        return if merged.is_empty() { None } else { Some(merged) };
    }
    let trimmed = user_edited.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn extract_tiff_frames(tiff_bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    use tiff::decoder::{Decoder, DecodingResult};
    use tiff::ColorType;

    const MAX_TIFF_DIM: u32 = 20_000;
    const MAX_TIFF_PIXELS: usize = 100_000_000;

    let mut frames = Vec::new();
    let Ok(mut decoder) = Decoder::new(Cursor::new(tiff_bytes)) else {
        if let Ok(img) = image::load_from_memory(tiff_bytes) {
            let mut out = Cursor::new(Vec::new());
            if img.write_to(&mut out, ImageFormat::Png).is_ok() {
                frames.push(out.into_inner());
            }
        }
        return if frames.is_empty() {
            Err("Failed to decode TIFF image".to_string())
        } else {
            Ok(frames)
        };
    };

    loop {
        let (w, h) = decoder
            .dimensions()
            .map_err(|e| format!("Invalid TIFF dimensions: {e}"))?;
        if w == 0 || h == 0 || w > MAX_TIFF_DIM || h > MAX_TIFF_DIM {
            return Err(format!("TIFF dimensions {w}x{h} exceed safety bounds"));
        }
        let total_pixels = (w as usize)
            .checked_mul(h as usize)
            .filter(|&n| n <= MAX_TIFF_PIXELS)
            .ok_or_else(|| format!("TIFF pixel count {w}x{h} overflows safety bounds"))?;

        if let (Ok(colortype), Ok(DecodingResult::U8(buf))) =
            (decoder.colortype(), decoder.read_image())
        {
            let dyn_opt: Option<DynamicImage> = match colortype {
                ColorType::Gray(8) => {
                    image::GrayImage::from_raw(w, h, buf).map(DynamicImage::ImageLuma8)
                }
                ColorType::RGB(8) => {
                    image::RgbImage::from_raw(w, h, buf).map(DynamicImage::ImageRgb8)
                }
                ColorType::RGBA(8) => {
                    image::RgbaImage::from_raw(w, h, buf).map(DynamicImage::ImageRgba8)
                }
                ColorType::Gray(1) => {
                    let row_bytes = (w as usize).div_ceil(8);
                    let required_bytes = (h as usize).checked_mul(row_bytes).ok_or_else(|| {
                        "TIFF 1-bit row stride overflows".to_string()
                    })?;
                    if buf.len() < required_bytes {
                        return Err("Truncated 1-bit TIFF image buffer".to_string());
                    }
                    let mut gray = Vec::with_capacity(total_pixels);
                    for row in 0..(h as usize) {
                        for col in 0..(w as usize) {
                            let byte_idx = row * row_bytes + (col / 8);
                            let bit = 7 - (col % 8);
                            let val = buf
                                .get(byte_idx)
                                .map(|b| if (b >> bit) & 1 == 1 { 255u8 } else { 0u8 })
                                .unwrap_or(255);
                            gray.push(val);
                        }
                    }
                    image::GrayImage::from_raw(w, h, gray).map(DynamicImage::ImageLuma8)
                }
                _ => None,
            };

            if let Some(dyn_img) = dyn_opt {
                let mut out = Cursor::new(Vec::new());
                if dyn_img.write_to(&mut out, ImageFormat::Png).is_ok() {
                    frames.push(out.into_inner());
                }
            }
        }

        if decoder.next_image().is_err() {
            break;
        }
    }

    if frames.is_empty() {
        if let Ok(img) = image::load_from_memory(tiff_bytes) {
            let mut out = Cursor::new(Vec::new());
            if img.write_to(&mut out, ImageFormat::Png).is_ok() {
                frames.push(out.into_inner());
            }
        }
    }

    if frames.is_empty() {
        Err("No valid TIFF frames decoded".to_string())
    } else {
        Ok(frames)
    }
}

fn decode_tiff_frames_to_png(tiff_bytes: &[u8]) -> Vec<Vec<u8>> {
    extract_tiff_frames(tiff_bytes).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t5_srv_02_tiff_gray1_overflow_dimensions_return_err_without_panic() {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2a\x00");
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        let mut push_tag = |tag: u16, typ: u16, cnt: u32, val: u32| {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&typ.to_le_bytes());
            tiff.extend_from_slice(&cnt.to_le_bytes());
            tiff.extend_from_slice(&val.to_le_bytes());
        };
        push_tag(256, 4, 1, 65536); // ImageWidth
        push_tag(257, 4, 1, 65536); // ImageLength
        push_tag(258, 3, 1, 1); // BitsPerSample = 1
        push_tag(262, 3, 1, 1); // PhotometricInterpretation = BlackIsZero
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let res = extract_tiff_frames(&tiff);
        assert!(
            res.is_err(),
            "overflow/truncated 1-bit TIFF must return Err without panic or OOM"
        );
    }
}
