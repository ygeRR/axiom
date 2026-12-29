use crate::db::{now_iso, DbPool};
use anyhow::{bail, Context};
use async_trait::async_trait;
use axum::body::Bytes;
use futures_util::Stream;
use rusqlite::params;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use tokio_util::io::ReaderStream;

#[derive(Debug, Clone)]
pub struct StoredBlob {
    pub sha256: String,
    pub storage_key: String, // relative to storage_root: "{s1}/{s2}/{sha256}.{ext}"
    pub byte_size: usize,
}

#[derive(Debug, Clone)]
pub struct ZipBlobEntry {
    pub storage_key: String,
    pub filename: String,
}

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

#[async_trait]
pub trait BlobStore: Send + Sync {
    async fn put_bytes(&self, data: &[u8], extension: &str) -> anyhow::Result<StoredBlob>;
    async fn get_bytes(&self, storage_key: &str) -> anyhow::Result<Vec<u8>>;
    async fn open_stream(&self, storage_key: &str) -> anyhow::Result<(ByteStream, u64)> {
        let bytes = self.get_bytes(storage_key).await?;
        let len = bytes.len() as u64;
        let stream = futures_util::stream::once(async move { Ok(Bytes::from(bytes)) });
        Ok((Box::pin(stream), len))
    }
    async fn exists(&self, storage_key: &str) -> anyhow::Result<bool>;
    async fn delete(&self, storage_key: &str) -> anyhow::Result<()>;
    async fn stream_zip(&self, entries: Vec<ZipBlobEntry>) -> anyhow::Result<ByteStream>;
    fn storage_root(&self) -> &Path;
}

#[derive(Clone)]
pub struct LocalBlobStore {
    storage_root: PathBuf,
    canonical_root: PathBuf,
}

impl LocalBlobStore {
    pub fn new(data_dir: &Path) -> anyhow::Result<Self> {
        let storage_root = data_dir.join("storage");
        std::fs::create_dir_all(&storage_root).with_context(|| {
            format!(
                "Failed creating CAS storage root at {}",
                storage_root.display()
            )
        })?;
        let canonical_root = std::fs::canonicalize(&storage_root).with_context(|| {
            format!(
                "Failed canonicalizing CAS storage root at {}",
                storage_root.display()
            )
        })?;
        Ok(Self {
            storage_root,
            canonical_root,
        })
    }

    pub fn is_valid_sha256(s: &str) -> bool {
        s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    pub fn sanitize_extension(ext: &str) -> String {
        let trimmed = ext.trim().trim_start_matches('.');
        let clean: String = trimmed
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(16)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        clean
    }

    pub fn build_storage_key(sha256: &str, ext: &str) -> anyhow::Result<String> {
        if !Self::is_valid_sha256(sha256) {
            bail!("Invalid SHA-256 digest: expected 64 lowercase hex characters");
        }
        let s1 = &sha256[0..2];
        let s2 = &sha256[2..4];
        let clean_ext = Self::sanitize_extension(ext);
        if clean_ext.is_empty() {
            Ok(format!("{s1}/{s2}/{sha256}"))
        } else {
            Ok(format!("{s1}/{s2}/{sha256}.{clean_ext}"))
        }
    }

    fn validate_relative_key(storage_key: &str) -> anyhow::Result<PathBuf> {
        let trimmed = storage_key.trim();
        if trimmed.is_empty()
            || trimmed.contains('\\')
            || trimmed.starts_with('/')
            || trimmed.contains('\0')
        {
            bail!("Invalid storage key format");
        }
        let rel = Path::new(trimmed);
        let mut clean = PathBuf::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(part) => {
                    let s = part.to_string_lossy();
                    if s == "." || s == ".." || s.starts_with('.') {
                        bail!("Forbidden path segment in storage key");
                    }
                    clean.push(part);
                }
                Component::ParentDir | Component::RootDir | Component::Prefix(_) | Component::CurDir => {
                    bail!("Path traversal component rejected in storage key");
                }
            }
        }
        let parts: Vec<_> = clean.components().collect();
        if parts.len() != 3 {
            bail!("Storage key must follow '{{s1}}/{{s2}}/{{sha256}}[.<ext>]' layout");
        }
        let file_name = clean
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("Missing filename in storage key"))?;
        let sha_part = file_name.split('.').next().unwrap_or("");
        if !Self::is_valid_sha256(sha_part) {
            bail!("Invalid SHA-256 filename in storage key");
        }
        Ok(clean)
    }

    fn resolve_existing_path(&self, storage_key: &str) -> anyhow::Result<PathBuf> {
        let rel = Self::validate_relative_key(storage_key)?;
        let candidate = self.canonical_root.join(rel);
        let canon = std::fs::canonicalize(&candidate)
            .with_context(|| format!("Blob not found at key '{storage_key}'"))?;
        if !canon.starts_with(&self.canonical_root) {
            bail!("Resolved blob path escaped canonical storage root");
        }
        Ok(canon)
    }

    fn resolve_target_path(&self, storage_key: &str) -> anyhow::Result<(PathBuf, PathBuf)> {
        let rel = Self::validate_relative_key(storage_key)?;
        let target = self.canonical_root.join(&rel);
        let parent = target
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Invalid target parent directory"))?
            .to_path_buf();
        std::fs::create_dir_all(&parent)?;
        let canon_parent = std::fs::canonicalize(&parent)?;
        if !canon_parent.starts_with(&self.canonical_root) {
            bail!("Target directory escaped canonical storage root");
        }
        let file_name = target
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("Missing file name"))?;
        let target_file = canon_parent.join(file_name);
        Ok((canon_parent, target_file))
    }
}

#[async_trait]
impl BlobStore for LocalBlobStore {
    async fn put_bytes(&self, data: &[u8], extension: &str) -> anyhow::Result<StoredBlob> {
        let mut hasher = Sha256::new();
        hasher.update(data);
        let sha256 = hex::encode(hasher.finalize());
        let storage_key = Self::build_storage_key(&sha256, extension)?;
        let byte_size = data.len();

        let store = self.clone();
        let bytes_owned = data.to_vec();
        let key_clone = storage_key.clone();
        let sha_clone = sha256.clone();

        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let (parent_dir, target_path) = store.resolve_target_path(&key_clone)?;
            if target_path.exists() {
                return Ok(());
            }
            let pid = std::process::id();
            let unique = uuid::Uuid::new_v4().simple().to_string();
            let tmp_name = format!(".{sha_clone}.{pid}.{unique}.tmp");
            let tmp_path = parent_dir.join(tmp_name);
            {
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp_path)?;
                f.write_all(&bytes_owned)?;
                f.sync_all()?;
            }
            match std::fs::rename(&tmp_path, &target_path) {
                Ok(()) => Ok(()),
                Err(err) => {
                    let _ = std::fs::remove_file(&tmp_path);
                    if target_path.exists() {
                        Ok(())
                    } else {
                        Err(err.into())
                    }
                }
            }
        })
        .await??;

        Ok(StoredBlob {
            sha256,
            storage_key,
            byte_size,
        })
    }

    async fn get_bytes(&self, storage_key: &str) -> anyhow::Result<Vec<u8>> {
        let store = self.clone();
        let key = storage_key.to_string();
        tokio::task::spawn_blocking(move || {
            let path = store.resolve_existing_path(&key)?;
            let bytes = std::fs::read(&path)?;
            Ok(bytes)
        })
        .await?
    }

    async fn open_stream(&self, storage_key: &str) -> anyhow::Result<(ByteStream, u64)> {
        let store = self.clone();
        let key = storage_key.to_string();
        let (std_file, len) = tokio::task::spawn_blocking(move || -> anyhow::Result<(std::fs::File, u64)> {
            let path = store.resolve_existing_path(&key)?;
            let file = std::fs::File::open(&path)?;
            let len = file.metadata()?.len();
            Ok((file, len))
        })
        .await??;
        let tokio_file = tokio::fs::File::from_std(std_file);
        let stream = ReaderStream::with_capacity(tokio_file, 64 * 1024);
        Ok((Box::pin(stream), len))
    }

    async fn exists(&self, storage_key: &str) -> anyhow::Result<bool> {
        let store = self.clone();
        let key = storage_key.to_string();
        tokio::task::spawn_blocking(move || {
            let rel = Self::validate_relative_key(&key)?;
            let candidate = store.canonical_root.join(rel);
            if !candidate.exists() {
                return Ok(false);
            }
            let canon = std::fs::canonicalize(&candidate)?;
            Ok(canon.starts_with(&store.canonical_root) && canon.is_file())
        })
        .await?
    }

    async fn delete(&self, storage_key: &str) -> anyhow::Result<()> {
        let store = self.clone();
        let key = storage_key.to_string();
        tokio::task::spawn_blocking(move || {
            let rel = Self::validate_relative_key(&key)?;
            let candidate = store.canonical_root.join(rel);
            if !candidate.exists() {
                return Ok(());
            }
            let canon = std::fs::canonicalize(&candidate)?;
            if !canon.starts_with(&store.canonical_root) {
                bail!("Resolved blob path escaped canonical storage root");
            }
            std::fs::remove_file(&canon)?;
            Ok(())
        })
        .await?
    }

    async fn stream_zip(&self, entries: Vec<ZipBlobEntry>) -> anyhow::Result<ByteStream> {
        if entries.is_empty() {
            bail!("No entries to archive");
        }

        let store = self.clone();
        let tmp_std_file: std::fs::File = tokio::task::spawn_blocking(move || -> anyhow::Result<std::fs::File> {
            let raw_names: Vec<String> = entries
                .iter()
                .map(|e| sanitize_zip_entry_name(&e.filename))
                .collect();
            let deduped_names = deduplicate_zip_filenames(raw_names);

            let mut resolved_items: Vec<(PathBuf, String)> = Vec::with_capacity(entries.len());
            for (entry, clean_name) in entries.into_iter().zip(deduped_names) {
                let path = store.resolve_existing_path(&entry.storage_key)?;
                if path.is_file() {
                    resolved_items.push((path, clean_name));
                }
            }
            if resolved_items.is_empty() {
                bail!("No attachment blobs found on disk");
            }

            let tmp = tempfile::tempfile().context("Failed creating temporary ZIP spool file")?;
            let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(tmp));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);

            for (path, entry_name) in resolved_items {
                zw.start_file(&entry_name, opts)?;
                let mut src = std::fs::File::open(&path)?;
                std::io::copy(&mut src, &mut zw)?;
            }

            let mut bw = zw.finish()?;
            bw.flush()?;
            let mut std_file = bw.into_inner().map_err(|e| anyhow::anyhow!("ZIP flush failed: {e}"))?;
            std_file.seek(SeekFrom::Start(0))?;
            Ok(std_file)
        })
        .await??;

        let tokio_file = tokio::fs::File::from_std(tmp_std_file);
        let stream = ReaderStream::with_capacity(tokio_file, 64 * 1024);
        Ok(Box::pin(stream))
    }

    fn storage_root(&self) -> &Path {
        &self.storage_root
    }
}

pub async fn ensure_cas_blob_row(
    db: &DbPool,
    blob: &StoredBlob,
    mime_type: &str,
    page_count: Option<i64>,
    ocr_status: &str,
) -> anyhow::Result<bool> {
    let sha256 = blob.sha256.clone();
    let storage_key = blob.storage_key.clone();
    let byte_size = blob.byte_size as i64;
    let mime = mime_type.to_string();
    let status = match ocr_status {
        "pending" | "processing" | "completed" | "skipped" | "failed" => ocr_status.to_string(),
        _ => "pending".to_string(),
    };
    let ts = now_iso();

    let inserted = db
        .call(move |conn| {
            let changes = conn.execute(
                "INSERT OR IGNORE INTO cas_blobs (
                    sha256, storage_key, byte_size, mime_type, page_count, ocr_status,
                    rotated_pages_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', ?7, ?7)",
                params![sha256, storage_key, byte_size, mime, page_count, status, ts],
            )?;
            Ok(changes > 0)
        })
        .await?;

    Ok(inserted)
}

/// Sanitizes an arbitrary filename (potentially containing Zip-Slip `../`, backslashes,
/// drive letters, or control characters) into a safe single-file archive entry name.
pub fn sanitize_zip_entry_name(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let mut safe_segments: Vec<String> = Vec::new();

    for seg in normalized.split('/') {
        let cleaned: String = seg
            .chars()
            .filter(|&c| c >= ' ' && c != '\x7f' && c != '\0')
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            continue;
        }
        // Strip Windows drive prefixes like "C:"
        if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' && trimmed.as_bytes()[0].is_ascii_alphabetic() {
            continue;
        }
        let no_colons: String = trimmed
            .chars()
            .map(|c| match c {
                ':' | '<' | '>' | '"' | '|' | '?' | '*' => '_',
                _ => c,
            })
            .collect();
        let final_seg = no_colons.trim().trim_matches('.').to_string();
        if !final_seg.is_empty() {
            safe_segments.push(final_seg);
        }
    }

    let candidate = safe_segments
        .pop()
        .unwrap_or_else(|| "attachment.bin".to_string());

    if candidate.len() <= 180 {
        return candidate;
    }

    // UTF-8 safe truncation preserving extension if possible
    if let Some(dot_idx) = candidate.rfind('.') {
        let ext = &candidate[dot_idx..];
        if ext.len() <= 16 {
            let stem_budget = 180usize.saturating_sub(ext.len());
            let mut end = 0;
            for (idx, ch) in candidate[..dot_idx].char_indices() {
                if idx + ch.len_utf8() > stem_budget {
                    break;
                }
                end = idx + ch.len_utf8();
            }
            if end > 0 {
                return format!("{}{}", &candidate[..end], ext);
            }
        }
    }

    let mut end = 0;
    for (idx, ch) in candidate.char_indices() {
        if idx + ch.len_utf8() > 180 {
            break;
        }
        end = idx + ch.len_utf8();
    }
    if end == 0 {
        "attachment.bin".to_string()
    } else {
        candidate[..end].to_string()
    }
}

pub fn deduplicate_zip_filenames(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for name in names {
        let base_name = if name.trim().is_empty() {
            "attachment.bin".to_string()
        } else {
            name
        };

        if used.insert(base_name.to_ascii_lowercase()) {
            out.push(base_name);
            continue;
        }

        let (stem, ext) = match base_name.rfind('.') {
            Some(idx) if idx > 0 => (&base_name[..idx], &base_name[idx..]),
            _ => (base_name.as_str(), ""),
        };

        let mut counter = 2usize;
        loop {
            let candidate = format!("{stem}_{counter}{ext}");
            if used.insert(candidate.to_ascii_lowercase()) {
                out.push(candidate);
                break;
            }
            counter += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_zip_entry_name_blocks_zip_slip_and_control_chars() {
        assert_eq!(sanitize_zip_entry_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_zip_entry_name("..\\..\\Windows\\evil.txt"), "evil.txt");
        assert_eq!(sanitize_zip_entry_name("C:\\temp\\report.pdf"), "report.pdf");
        assert_eq!(sanitize_zip_entry_name("../.."), "attachment.bin");
        assert_eq!(sanitize_zip_entry_name("fatura\x00_2026.pdf"), "fatura_2026.pdf");
    }

    #[test]
    fn deduplicate_zip_filenames_handles_case_insensitive_collisions() {
        let deduped = deduplicate_zip_filenames(vec![
            "Report.pdf".to_string(),
            "report.pdf".to_string(),
            "report.pdf".to_string(),
            "README".to_string(),
            "readme".to_string(),
        ]);
        assert_eq!(
            deduped,
            vec!["Report.pdf", "report_2.pdf", "report_3.pdf", "README", "readme_2"]
        );
    }

    #[test]
    fn storage_key_rejects_traversal_and_bad_hashes() {
        assert!(LocalBlobStore::build_storage_key("../etc/passwd", "pdf").is_err());
        assert!(LocalBlobStore::build_storage_key(&"A".repeat(64), "pdf").is_err());
        let valid = "a".repeat(64);
        assert_eq!(
            LocalBlobStore::build_storage_key(&valid, ".PDF").unwrap(),
            format!("aa/aa/{valid}.pdf")
        );
    }
}
