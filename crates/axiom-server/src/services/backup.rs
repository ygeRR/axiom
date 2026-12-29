use crate::db::{now_iso, DbPool, MIGRATIONS};
use crate::error::{AppError, AppResult};
use crate::services::crypto::CryptoService;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::Context;
use argon2::Argon2;
use axiom_shared::{app_version_tag, BackupManifestDto, BackupStatsDto, ExportBackupRequest};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chrono::Utc;
use rand::RngCore as _;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use zeroize::Zeroizing;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub const BACKUP_FORMAT_VERSION: u32 = 1;
pub const MAX_BACKUP_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
const MAX_UNCOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
const MAX_ZIP_ENTRIES: usize = 100_000;
const MAX_SMALL_META_BYTES: u64 = 64 * 1024; // 64 KiB for manifest / key files
pub const MIN_PASSPHRASE_CHARS: usize = 8;
pub const MAX_PASSPHRASE_CHARS: usize = 256;
const BACKUP_KEY_AAD: &[u8] = b"axiom-backup-master-key-v1";
const PENDING_RESTORE_DIR: &str = ".pending_restore";
const READY_MARKER_FILE: &str = "READY.json";
const MAX_PRE_RESTORE_BACKUPS: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EncryptedMasterKeyEnvelope {
    kdf: String,
    cipher: String,
    salt_b64: String,
    iv_b64: String,
    ciphertext_b64: String,
}

/// Holds a temporary directory containing the generated backup `.zip` file and removes the
/// temporary directory automatically when dropped after HTTP streaming completes.
pub struct TempBackupArchive {
    temp_dir: PathBuf,
    zip_path: PathBuf,
}

impl TempBackupArchive {
    pub fn zip_path(&self) -> &Path {
        &self.zip_path
    }
}

impl Drop for TempBackupArchive {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

struct TempDirRollback {
    dir: PathBuf,
    committed: bool,
}

impl TempDirRollback {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            committed: false,
        }
    }
}

impl Drop for TempDirRollback {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn derive_passphrase_key(passphrase: &str, salt: &[u8; 16]) -> AppResult<Zeroizing<[u8; 32]>> {
    let mut derived = Zeroizing::new([0u8; 32]);
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, derived.as_mut())
        .map_err(|e| AppError::Internal(format!("Argon2id key derivation failed: {e}")))?;
    Ok(derived)
}

fn encrypt_master_key_with_passphrase(
    master_key_hex: &str,
    passphrase: &str,
) -> AppResult<EncryptedMasterKeyEnvelope> {
    let mut salt = [0u8; 16];
    let mut iv = [0u8; 12];
    rand::rng().fill_bytes(&mut salt);
    rand::rng().fill_bytes(&mut iv);

    let derived = derive_passphrase_key(passphrase, &salt)?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(derived.as_ref()));
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: master_key_hex.as_bytes(),
                aad: BACKUP_KEY_AAD,
            },
        )
        .map_err(|e| AppError::Internal(format!("Failed encrypting backup master key: {e}")))?;

    Ok(EncryptedMasterKeyEnvelope {
        kdf: "argon2id".to_string(),
        cipher: "aes-256-gcm".to_string(),
        salt_b64: B64.encode(salt),
        iv_b64: B64.encode(iv),
        ciphertext_b64: B64.encode(ct),
    })
}

fn decrypt_master_key_with_passphrase(
    envelope: &EncryptedMasterKeyEnvelope,
    passphrase: &str,
) -> AppResult<Zeroizing<[u8; 32]>> {
    if envelope.kdf != "argon2id" || envelope.cipher != "aes-256-gcm" {
        return Err(AppError::BadRequest(
            "Unsupported backup encryption algorithm".to_string(),
        ));
    }
    let salt_vec = B64
        .decode(envelope.salt_b64.trim())
        .map_err(|_| AppError::BadRequest("Corrupted backup key salt".to_string()))?;
    let iv_vec = B64
        .decode(envelope.iv_b64.trim())
        .map_err(|_| AppError::BadRequest("Corrupted backup key IV".to_string()))?;
    let ct_vec = B64
        .decode(envelope.ciphertext_b64.trim())
        .map_err(|_| AppError::BadRequest("Corrupted backup encrypted key".to_string()))?;

    let salt: [u8; 16] = salt_vec
        .try_into()
        .map_err(|_| AppError::BadRequest("Invalid backup salt length".to_string()))?;
    let iv: [u8; 12] = iv_vec
        .try_into()
        .map_err(|_| AppError::BadRequest("Invalid backup IV length".to_string()))?;

    let derived = derive_passphrase_key(passphrase, &salt)?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(derived.as_ref()));
    let plain = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: ct_vec.as_slice(),
                    aad: BACKUP_KEY_AAD,
                },
            )
            .map_err(|_| AppError::BadRequest("Incorrect backup passphrase.".to_string()))?,
    );

    parse_raw_or_hex_master_key(&plain)
}

fn parse_raw_or_hex_master_key(raw_bytes: &[u8]) -> AppResult<Zeroizing<[u8; 32]>> {
    if raw_bytes.len() == 32 {
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(raw_bytes);
        return Ok(out);
    }
    let text = Zeroizing::new(
        std::str::from_utf8(raw_bytes)
            .map_err(|_| AppError::BadRequest("Invalid master key encoding in backup".to_string()))?
            .trim()
            .to_string(),
    );
    if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        let decoded = Zeroizing::new(
            hex::decode(text.as_bytes())
                .map_err(|_| AppError::BadRequest("Invalid hex master key in backup".to_string()))?,
        );
        if decoded.len() == 32 {
            let mut out = Zeroizing::new([0u8; 32]);
            out.copy_from_slice(&decoded);
            return Ok(out);
        }
    }
    Err(AppError::BadRequest(
        "Invalid master key length in backup (expected 64-char hex or 32 bytes)".to_string(),
    ))
}

fn is_lower_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates a CAS storage leaf filename against `LocalBlobStore::build_storage_key` grammar:
/// either `<64-hex-sha256>` or `<64-hex-sha256>.<1..=16 lowercase ascii alphanumeric ext>`,
/// whose first 4 hex digits match `d1`/`d2`.
fn is_valid_storage_leaf(d1: &str, d2: &str, leaf: &str) -> bool {
    if d1.len() != 2 || d2.len() != 2 || !is_lower_hex(d1) || !is_lower_hex(d2) {
        return false;
    }
    let (sha, ext_opt) = match leaf.split_once('.') {
        Some((s, e)) => (s, Some(e)),
        None => (leaf, None),
    };
    if sha.len() != 64 || !is_lower_hex(sha) || &sha[0..2] != d1 || &sha[2..4] != d2 {
        return false;
    }
    match ext_opt {
        None => true,
        Some(ext) => {
            !ext.is_empty()
                && ext.len() <= 16
                && ext
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9'))
        }
    }
}

fn collect_storage_blobs(storage_root: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    if !storage_root.is_dir() {
        return Ok(out);
    }
    for l1 in fs::read_dir(storage_root)? {
        let l1 = l1?;
        let p1 = l1.path();
        if !p1.is_dir() {
            continue;
        }
        let Some(d1) = p1.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if d1.len() != 2 || !is_lower_hex(d1) {
            continue;
        }
        for l2 in fs::read_dir(&p1)? {
            let l2 = l2?;
            let p2 = l2.path();
            if !p2.is_dir() {
                continue;
            }
            let Some(d2) = p2.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if d2.len() != 2 || !is_lower_hex(d2) {
                continue;
            }
            for leaf in fs::read_dir(&p2)? {
                let leaf = leaf?;
                let pleaf = leaf.path();
                if !pleaf.is_file() {
                    continue;
                }
                let Some(leaf_name) = pleaf.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if is_valid_storage_leaf(d1, d2, leaf_name) {
                    out.push((format!("storage/{d1}/{d2}/{leaf_name}"), pleaf));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn query_snapshot_stats(conn: &Connection) -> rusqlite::Result<(i64, BackupStatsDto)> {
    let schema_version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let emails: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM emails WHERE is_trashed = 0",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let projects: i64 = conn
        .query_row("SELECT COUNT(*) FROM projects", [], |r| r.get(0))
        .unwrap_or(0);
    let attachments: i64 = conn
        .query_row("SELECT COUNT(*) FROM email_attachments", [], |r| r.get(0))
        .unwrap_or(0);
    Ok((
        schema_version,
        BackupStatsDto {
            emails: emails.max(0) as usize,
            projects: projects.max(0) as usize,
            attachments: attachments.max(0) as usize,
            storage_blobs: 0,
        },
    ))
}

/// Creates a consistent hot-backup `.zip` archive using SQLite `VACUUM INTO` without interrupting
/// the running server.
pub fn create_backup_zip_sync(
    data_dir: &Path,
    db: &DbPool,
    crypto: &CryptoService,
    req: &ExportBackupRequest,
) -> AppResult<(TempBackupArchive, BackupManifestDto)> {
    let passphrase_opt = if req.encrypt_with_passphrase {
        let raw_pw = req.passphrase.as_deref().unwrap_or("");
        if raw_pw.trim().is_empty() {
            return Err(AppError::BadRequest(
                "Please enter a passphrase to encrypt the backup.".to_string(),
            ));
        }
        let char_len = raw_pw.chars().count();
        if char_len < MIN_PASSPHRASE_CHARS {
            return Err(AppError::BadRequest(format!(
                "Backup passphrase must be at least {MIN_PASSPHRASE_CHARS} characters."
            )));
        }
        if char_len > MAX_PASSPHRASE_CHARS {
            return Err(AppError::BadRequest(format!(
                "Backup passphrase cannot exceed {MAX_PASSPHRASE_CHARS} characters."
            )));
        }
        Some(raw_pw)
    } else {
        None
    };

    fs::create_dir_all(data_dir)
        .map_err(|e| AppError::Internal(format!("Failed preparing data directory: {e}")))?;
    let temp_dir = data_dir.join(format!(".backup_export_{}", Uuid::new_v4()));
    fs::create_dir_all(&temp_dir)
        .map_err(|e| AppError::Internal(format!("Failed creating backup temp dir: {e}")))?;
    let mut rollback = TempDirRollback::new(temp_dir.clone());

    let snap_db_path = temp_dir.join("sqlite.db");
    let snap_db_str = snap_db_path.to_str().ok_or_else(|| {
        AppError::Internal("Data directory path contains non-UTF8 characters".to_string())
    })?;

    {
        let conn = db
            .connect()
            .map_err(|e| AppError::Internal(format!("Failed opening database for backup: {e}")))?;
        conn.execute("VACUUM INTO ?1", params![snap_db_str])
            .map_err(|e| AppError::Internal(format!("SQLite VACUUM INTO snapshot failed: {e}")))?;
    }

    let (schema_version, mut stats) = {
        let snap_conn = Connection::open_with_flags(&snap_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| AppError::Internal(format!("Failed inspecting backup snapshot: {e}")))?;
        query_snapshot_stats(&snap_conn)
            .map_err(|e| AppError::Internal(format!("Failed querying snapshot stats: {e}")))?
    };

    let blob_entries = if req.include_attachments {
        collect_storage_blobs(&data_dir.join("storage"))
            .map_err(|e| AppError::Internal(format!("Failed scanning storage blobs: {e}")))?
    } else {
        Vec::new()
    };
    stats.storage_blobs = blob_entries.len();

    let manifest = BackupManifestDto {
        format_version: BACKUP_FORMAT_VERSION,
        app_version: app_version_tag(),
        schema_version,
        created_at: now_iso(),
        encrypted_master_key: passphrase_opt.is_some(),
        includes_attachments: req.include_attachments,
        stats,
    };

    let zip_path = temp_dir.join("axiom-backup.zip");
    {
        let zip_file = File::create(&zip_path)
            .map_err(|e| AppError::Internal(format!("Failed creating backup zip: {e}")))?;
        let mut zw = ZipWriter::new(zip_file);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o600);

        // 1) manifest.json
        let manifest_json = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| AppError::Internal(format!("Failed serializing manifest: {e}")))?;
        zw.start_file("manifest.json", opts)
            .map_err(|e| AppError::Internal(format!("Zip write error: {e}")))?;
        zw.write_all(&manifest_json)
            .map_err(|e| AppError::Internal(format!("Zip write error: {e}")))?;

        // 2) Master key (encrypted with Argon2id + AES-256-GCM when passphrase enabled, otherwise canonical 64-char hex)
        let key_hex = crypto.export_master_key_hex();
        if let Some(pw) = passphrase_opt {
            let env = encrypt_master_key_with_passphrase(&key_hex, pw)?;
            let env_bytes = serde_json::to_vec_pretty(&env)
                .map_err(|e| AppError::Internal(format!("Failed serializing key envelope: {e}")))?;
            zw.start_file("master.key.enc", opts)
                .map_err(|e| AppError::Internal(format!("Zip write error: {e}")))?;
            zw.write_all(&env_bytes)
                .map_err(|e| AppError::Internal(format!("Zip write error: {e}")))?;
        } else {
            let line = Zeroizing::new(format!("{}\n", key_hex.as_str()));
            zw.start_file(".master.key", opts)
                .map_err(|e| AppError::Internal(format!("Zip write error: {e}")))?;
            zw.write_all(line.as_bytes())
                .map_err(|e| AppError::Internal(format!("Zip write error: {e}")))?;
        }

        // 3) sqlite.db snapshot
        zw.start_file("sqlite.db", opts)
            .map_err(|e| AppError::Internal(format!("Zip write error: {e}")))?;
        {
            let mut db_f = File::open(&snap_db_path)
                .map_err(|e| AppError::Internal(format!("Failed reading snapshot DB: {e}")))?;
            io::copy(&mut db_f, &mut zw)
                .map_err(|e| AppError::Internal(format!("Failed zipping snapshot DB: {e}")))?;
        }

        // 4) storage/<aa>/<bb>/<sha256> CAS attachment blobs
        for (arc_name, src_path) in &blob_entries {
            if let Ok(mut bf) = File::open(src_path) {
                zw.start_file(arc_name, opts)
                    .map_err(|e| AppError::Internal(format!("Zip write error: {e}")))?;
                io::copy(&mut bf, &mut zw)
                    .map_err(|e| AppError::Internal(format!("Failed zipping attachment blob: {e}")))?;
            }
        }

        zw.finish()
            .map_err(|e| AppError::Internal(format!("Failed finalizing backup zip: {e}")))?;
    }

    // Free the raw snapshot copy immediately so only the compressed zip remains during streaming
    let _ = fs::remove_file(&snap_db_path);

    rollback.committed = true;
    Ok((
        TempBackupArchive { temp_dir, zip_path },
        manifest,
    ))
}

enum AllowedBackupEntry {
    Manifest,
    SqliteDb,
    PlainMasterKey,
    EncryptedMasterKey,
    StorageBlob(String, String, String),
}

fn classify_backup_entry_path(name: &str) -> AppResult<AllowedBackupEntry> {
    if name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains("..")
        || name.bytes().any(|b| b < 0x20)
    {
        return Err(AppError::BadRequest(format!(
            "Unsafe path in backup archive: {name}"
        )));
    }
    match name {
        "manifest.json" => Ok(AllowedBackupEntry::Manifest),
        "sqlite.db" => Ok(AllowedBackupEntry::SqliteDb),
        ".master.key" => Ok(AllowedBackupEntry::PlainMasterKey),
        "master.key.enc" => Ok(AllowedBackupEntry::EncryptedMasterKey),
        _ => {
            let parts: Vec<&str> = name.split('/').collect();
            if parts.len() == 4 && parts[0] == "storage" {
                let (d1, d2, leaf) = (parts[1], parts[2], parts[3]);
                if is_valid_storage_leaf(d1, d2, leaf) {
                    return Ok(AllowedBackupEntry::StorageBlob(
                        d1.to_string(),
                        d2.to_string(),
                        leaf.to_string(),
                    ));
                }
            }
            Err(AppError::BadRequest(format!(
                "Unexpected file in backup archive: {name}"
            )))
        }
    }
}

fn copy_bounded<R: Read, W: Write>(
    reader: R,
    writer: &mut W,
    remaining_budget: &mut u64,
    entry_cap: u64,
) -> AppResult<u64> {
    let max_allowed = (*remaining_budget).min(entry_cap);
    let mut limited = reader.take(max_allowed.saturating_add(1));
    let written = io::copy(&mut limited, writer)
        .map_err(|e| AppError::BadRequest(format!("Failed extracting backup entry: {e}")))?;
    if written > max_allowed {
        return Err(AppError::BadRequest(
            "Backup archive exceeds maximum allowed uncompressed size".to_string(),
        ));
    }
    *remaining_budget = remaining_budget.saturating_sub(written);
    Ok(written)
}

fn write_private_key_file(path: &Path, key_bytes: &[u8; 32]) -> io::Result<()> {
    let hex_line = Zeroizing::new(format!("{}\n", hex::encode(key_bytes)));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(hex_line.as_bytes())?;
        f.sync_all()?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        f.write_all(hex_line.as_bytes())?;
        f.sync_all()?;
    }
    Ok(())
}

fn verify_backup_sqlite_and_key(
    sqlite_path: &Path,
    key_bytes: &[u8; 32],
    max_supported_schema: i64,
) -> AppResult<BackupStatsDto> {
    let conn = Connection::open_with_flags(sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| AppError::BadRequest(format!("Invalid SQLite database in backup: {e}")))?;

    let integrity: String = conn
        .query_row("PRAGMA quick_check;", [], |r| r.get(0))
        .map_err(|e| AppError::BadRequest(format!("Corrupted SQLite database in backup: {e}")))?;
    if !integrity.eq_ignore_ascii_case("ok") {
        return Err(AppError::BadRequest(format!(
            "Backup SQLite integrity check failed: {integrity}"
        )));
    }

    let (schema_version, stats) = query_snapshot_stats(&conn).map_err(|_| {
        AppError::BadRequest("Backup SQLite database is missing Axiom schema tables".to_string())
    })?;
    if schema_version <= 0 {
        return Err(AppError::BadRequest(
            "Backup SQLite database has no applied Axiom migrations".to_string(),
        ));
    }
    if schema_version > max_supported_schema {
        return Err(AppError::BadRequest(format!(
            "Backup comes from a newer Axiom schema (v{schema_version} > supported v{max_supported_schema}). Update Axiom first."
        )));
    }

    let admin_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM users WHERE role = 'admin'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| AppError::BadRequest("Backup database has no users table".to_string()))?;
    if admin_count < 1 {
        return Err(AppError::BadRequest(
            "Backup database does not contain an administrator account".to_string(),
        ));
    }

    // Verify that the resolved master key decrypts existing encrypted credentials in the snapshot
    let test_crypto = CryptoService::from_raw_key_bytes(*key_bytes);
    for sql in [
        "SELECT credentials_enc FROM email_accounts WHERE length(trim(COALESCE(credentials_enc, ''))) > 0 LIMIT 20",
        "SELECT smtp_config_enc FROM email_accounts WHERE length(trim(COALESCE(smtp_config_enc, ''))) > 0 LIMIT 20",
        "SELECT api_key_enc FROM llm_providers WHERE length(trim(COALESCE(api_key_enc, ''))) > 0 LIMIT 20",
        "SELECT config_enc FROM notification_channels WHERE length(trim(COALESCE(config_enc, ''))) > 0 LIMIT 20",
    ] {
        if let Ok(mut stmt) = conn.prepare(sql) {
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| AppError::BadRequest(format!("Backup inspection error: {e}")))?;
            for enc_res in rows {
                let enc = enc_res
                    .map_err(|e| AppError::BadRequest(format!("Backup inspection error: {e}")))?;
                if test_crypto.decrypt(&enc).is_err() {
                    return Err(AppError::BadRequest(
                        "Backup master key does not match encrypted credentials in backup database."
                            .to_string(),
                    ));
                }
            }
        }
    }

    Ok(stats)
}

/// Validates an uploaded `.zip` backup archive, verifies SQLite integrity and passphrase/key
/// consistency, and atomically stages it into `data/.pending_restore/` for startup restoration.
pub fn validate_and_stage_backup_zip_sync(
    data_dir: &Path,
    zip_path: &Path,
    passphrase: Option<&str>,
) -> AppResult<BackupManifestDto> {
    let zip_file = File::open(zip_path)
        .map_err(|e| AppError::BadRequest(format!("Failed opening uploaded backup: {e}")))?;
    let mut archive = ZipArchive::new(zip_file)
        .map_err(|_| AppError::BadRequest("Uploaded file is not a valid ZIP archive.".to_string()))?;

    if archive.is_empty() {
        return Err(AppError::BadRequest("Backup ZIP archive is empty.".to_string()));
    }
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(AppError::BadRequest(
            "Backup ZIP archive has too many entries.".to_string(),
        ));
    }

    fs::create_dir_all(data_dir)
        .map_err(|e| AppError::Internal(format!("Failed creating data directory: {e}")))?;
    let stage_tmp = data_dir.join(format!(".pending_restore_tmp_{}", Uuid::new_v4()));
    fs::create_dir_all(&stage_tmp)
        .map_err(|e| AppError::Internal(format!("Failed creating staging directory: {e}")))?;
    let mut rollback = TempDirRollback::new(stage_tmp.clone());

    let mut remaining_budget = MAX_UNCOMPRESSED_BYTES;
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut plain_key_bytes: Option<Zeroizing<Vec<u8>>> = None;
    let mut enc_key_bytes: Option<Vec<u8>> = None;
    let mut saw_sqlite = false;
    let mut staged_blobs = 0usize;

    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .map_err(|e| AppError::BadRequest(format!("Corrupted ZIP entry: {e}")))?;
        if entry.is_symlink() {
            return Err(AppError::BadRequest(
                "Symlinks are not permitted in backup archives.".to_string(),
            ));
        }
        let raw_name = entry.name().to_string();
        if entry.is_dir() || raw_name.ends_with('/') {
            continue;
        }

        match classify_backup_entry_path(&raw_name)? {
            AllowedBackupEntry::Manifest => {
                if manifest_bytes.is_some() {
                    return Err(AppError::BadRequest(
                        "Duplicate manifest.json in backup archive.".to_string(),
                    ));
                }
                let mut buf = Vec::new();
                copy_bounded(entry, &mut buf, &mut remaining_budget, MAX_SMALL_META_BYTES)?;
                manifest_bytes = Some(buf);
            }
            AllowedBackupEntry::PlainMasterKey => {
                if plain_key_bytes.is_some() {
                    return Err(AppError::BadRequest(
                        "Duplicate .master.key in backup archive.".to_string(),
                    ));
                }
                let mut buf = Zeroizing::new(Vec::new());
                copy_bounded(entry, &mut *buf, &mut remaining_budget, MAX_SMALL_META_BYTES)?;
                plain_key_bytes = Some(buf);
            }
            AllowedBackupEntry::EncryptedMasterKey => {
                if enc_key_bytes.is_some() {
                    return Err(AppError::BadRequest(
                        "Duplicate master.key.enc in backup archive.".to_string(),
                    ));
                }
                let mut buf = Vec::new();
                copy_bounded(entry, &mut buf, &mut remaining_budget, MAX_SMALL_META_BYTES)?;
                enc_key_bytes = Some(buf);
            }
            AllowedBackupEntry::SqliteDb => {
                if saw_sqlite {
                    return Err(AppError::BadRequest(
                        "Duplicate sqlite.db in backup archive.".to_string(),
                    ));
                }
                let dst = stage_tmp.join("sqlite.db");
                let mut out_f = File::create(&dst).map_err(|e| {
                    AppError::Internal(format!("Failed writing staged sqlite.db: {e}"))
                })?;
                let written =
                    copy_bounded(entry, &mut out_f, &mut remaining_budget, MAX_UNCOMPRESSED_BYTES)?;
                out_f.sync_all().map_err(|e| {
                    AppError::Internal(format!("Failed syncing staged sqlite.db: {e}"))
                })?;
                if written == 0 {
                    return Err(AppError::BadRequest(
                        "Backup sqlite.db is empty.".to_string(),
                    ));
                }
                saw_sqlite = true;
            }
            AllowedBackupEntry::StorageBlob(d1, d2, sha) => {
                let blob_dir = stage_tmp.join("storage").join(&d1).join(&d2);
                fs::create_dir_all(&blob_dir).map_err(|e| {
                    AppError::Internal(format!("Failed creating staged blob dir: {e}"))
                })?;
                let dst = blob_dir.join(&sha);
                let mut out_f = File::create(&dst).map_err(|e| {
                    AppError::Internal(format!("Failed writing staged attachment blob: {e}"))
                })?;
                copy_bounded(entry, &mut out_f, &mut remaining_budget, MAX_UNCOMPRESSED_BYTES)?;
                staged_blobs += 1;
            }
        }
    }

    if !saw_sqlite {
        return Err(AppError::BadRequest(
            "Backup archive is missing sqlite.db.".to_string(),
        ));
    }
    let manifest_raw = manifest_bytes.ok_or_else(|| {
        AppError::BadRequest("Backup archive is missing manifest.json.".to_string())
    })?;
    let mut manifest: BackupManifestDto = serde_json::from_slice(&manifest_raw)
        .map_err(|_| AppError::BadRequest("Invalid manifest.json in backup archive.".to_string()))?;

    if manifest.format_version != BACKUP_FORMAT_VERSION {
        return Err(AppError::BadRequest(format!(
            "Unsupported backup format version {} (expected {}).",
            manifest.format_version, BACKUP_FORMAT_VERSION
        )));
    }

    let max_supported_schema = MIGRATIONS.last().map(|m| m.version).unwrap_or(10);
    if manifest.schema_version > max_supported_schema {
        return Err(AppError::BadRequest(format!(
            "Backup requires a newer version of Axiom (backup schema v{} > server schema v{}).",
            manifest.schema_version, max_supported_schema
        )));
    }

    if plain_key_bytes.is_some() && enc_key_bytes.is_some() {
        return Err(AppError::BadRequest(
            "Backup archive contains both plain and encrypted master key files.".to_string(),
        ));
    }

    let resolved_key: Zeroizing<[u8; 32]> = if let Some(enc_raw) = enc_key_bytes {
        let pw = passphrase.unwrap_or("");
        if pw.trim().is_empty() {
            return Err(AppError::BadRequest(
                "This backup is encrypted with a passphrase — please enter the passphrase."
                    .to_string(),
            ));
        }
        let env: EncryptedMasterKeyEnvelope = serde_json::from_slice(&enc_raw).map_err(|_| {
            AppError::BadRequest("Corrupted master.key.enc in backup archive.".to_string())
        })?;
        decrypt_master_key_with_passphrase(&env, pw)?
    } else if let Some(plain_raw) = plain_key_bytes {
        if manifest.encrypted_master_key {
            return Err(AppError::BadRequest(
                "Backup manifest indicates encrypted key, but plain key was found.".to_string(),
            ));
        }
        parse_raw_or_hex_master_key(&plain_raw)?
    } else {
        return Err(AppError::BadRequest(
            "Backup archive is missing .master.key.".to_string(),
        ));
    };

    // Verify SQLite integrity, schema, admin presence, and key-to-DB decryption before committing
    let mut verified_stats = verify_backup_sqlite_and_key(
        &stage_tmp.join("sqlite.db"),
        &resolved_key,
        max_supported_schema,
    )?;
    verified_stats.storage_blobs = staged_blobs;
    manifest.stats = verified_stats;

    write_private_key_file(&stage_tmp.join(".master.key"), &resolved_key)
        .map_err(|e| AppError::Internal(format!("Failed staging master key: {e}")))?;

    let ready_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| AppError::Internal(format!("Failed writing restore marker: {e}")))?;
    fs::write(stage_tmp.join(READY_MARKER_FILE), ready_bytes)
        .map_err(|e| AppError::Internal(format!("Failed writing restore marker: {e}")))?;

    let pending_dir = data_dir.join(PENDING_RESTORE_DIR);
    if pending_dir.exists() {
        fs::remove_dir_all(&pending_dir).map_err(|e| {
            AppError::Internal(format!("Failed clearing previous pending restore: {e}"))
        })?;
    }
    fs::rename(&stage_tmp, &pending_dir)
        .map_err(|e| AppError::Internal(format!("Failed committing staged restore: {e}")))?;

    rollback.committed = true;
    Ok(manifest)
}

fn copy_file_durable(src: &Path, dst: &Path, private_0600: bool) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut reader = File::open(src)?;
    #[cfg(unix)]
    let mut writer = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        if private_0600 {
            opts.mode(0o600);
        }
        opts.open(dst)?
    };
    #[cfg(not(unix))]
    let mut writer = {
        let _ = private_0600;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(dst)?
    };
    io::copy(&mut reader, &mut writer)?;
    writer.sync_all()?;
    #[cfg(unix)]
    if private_0600 {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dst, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Copies `src` to a sibling temp file, fsyncs it, and atomically replaces `dst` without
/// deleting `src` — ensuring retries remain idempotent after mid-restore crashes or I/O errors.
fn install_file_idempotent(src: &Path, dst: &Path, private_0600: bool) -> io::Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let leaf = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{leaf}.restore_tmp_{}", Uuid::new_v4()));
    let copy_res = copy_file_durable(src, &tmp, private_0600);
    if let Err(e) = copy_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    match fs::rename(&tmp, dst) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            #[cfg(windows)]
            {
                if dst.exists() && fs::remove_file(dst).is_ok() {
                    if fs::rename(&tmp, dst).is_ok() {
                        return Ok(());
                    }
                }
            }
            let _ = fs::remove_file(&tmp);
            Err(first_err)
        }
    }
}

fn rollback_from_safety_backup(safety_dir: &Path, data_dir: &Path) {
    for (name, private_0600) in [
        ("sqlite.db", false),
        ("sqlite.db-wal", false),
        ("sqlite.db-shm", false),
        (".master.key", true),
    ] {
        let src = safety_dir.join(name);
        if src.is_file() {
            if let Err(e) = install_file_idempotent(&src, &data_dir.join(name), private_0600) {
                tracing::error!(
                    file = name,
                    error = %e,
                    "Failed rolling back pre-restore safety file"
                );
            }
        }
    }
}

fn prune_old_pre_restore_backups(backups_root: &Path) {
    let Ok(entries) = fs::read_dir(backups_root) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with("pre-restore-"))
        })
        .collect();
    dirs.sort();
    while dirs.len() > MAX_PRE_RESTORE_BACKUPS {
        let oldest = dirs.remove(0);
        let _ = fs::remove_dir_all(oldest);
    }
}

/// Applies a staged backup from `data/.pending_restore/` BEFORE opening any SQLite or master-key
/// handles. Automatically preserves the previous database & master key inside
/// `data/backups/pre-restore-<timestamp>/`.
///
/// Crash-safe & idempotent: staged files and `READY.json` remain intact until `sqlite.db`,
/// `.master.key`, and all CAS `storage/` blobs are durably installed, and any failure while
/// swapping `sqlite.db` or `.master.key` rolls back from the safety snapshot before returning `Err`.
pub fn apply_pending_restore_if_present(data_dir: &Path) -> anyhow::Result<bool> {
    let pending_dir = data_dir.join(PENDING_RESTORE_DIR);
    if !pending_dir.exists() {
        return Ok(false);
    }

    let ready_path = pending_dir.join(READY_MARKER_FILE);
    let staged_db = pending_dir.join("sqlite.db");
    let staged_key = pending_dir.join(".master.key");

    if !ready_path.is_file() || !staged_db.is_file() || !staged_key.is_file() {
        tracing::warn!(
            pending_dir = %pending_dir.display(),
            "Incomplete .pending_restore directory found without READY marker; cleaning up"
        );
        let _ = fs::remove_dir_all(&pending_dir);
        return Ok(false);
    }

    let cur_db = data_dir.join("sqlite.db");
    let cur_wal = data_dir.join("sqlite.db-wal");
    let cur_shm = data_dir.join("sqlite.db-shm");
    let cur_key = data_dir.join(".master.key");

    let mut safety_dir_opt: Option<PathBuf> = None;
    if cur_db.exists() || cur_key.exists() {
        let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f");
        let safety_dir = data_dir.join("backups").join(format!("pre-restore-{stamp}"));
        fs::create_dir_all(&safety_dir).with_context(|| {
            format!(
                "Failed creating pre-restore safety backup directory {}",
                safety_dir.display()
            )
        })?;
        for (src, name, private_0600) in [
            (&cur_db, "sqlite.db", false),
            (&cur_wal, "sqlite.db-wal", false),
            (&cur_shm, "sqlite.db-shm", false),
            (&cur_key, ".master.key", true),
        ] {
            if src.exists() {
                copy_file_durable(src, &safety_dir.join(name), private_0600).with_context(|| {
                    format!("Failed backing up existing {name} before restore")
                })?;
            }
        }
        prune_old_pre_restore_backups(&data_dir.join("backups"));
        safety_dir_opt = Some(safety_dir);
    }

    // Install restored sqlite.db and .master.key via durable copy + atomic rename while keeping
    // .pending_restore/ completely intact until every step succeeds.
    if let Err(e) = (|| -> anyhow::Result<()> {
        let _ = fs::remove_file(&cur_wal);
        let _ = fs::remove_file(&cur_shm);

        install_file_idempotent(&staged_db, &cur_db, false)
            .context("Failed installing restored sqlite.db")?;
        install_file_idempotent(&staged_key, &cur_key, true)
            .context("Failed installing restored .master.key")?;
        Ok(())
    })() {
        if let Some(ref safety_dir) = safety_dir_opt {
            rollback_from_safety_backup(safety_dir, data_dir);
        }
        return Err(e);
    }

    let staged_storage = pending_dir.join("storage");
    if staged_storage.is_dir() {
        let target_storage = data_dir.join("storage");
        fs::create_dir_all(&target_storage)?;
        for (rel, src_blob) in collect_storage_blobs(&staged_storage)? {
            if let Some(sub) = rel.strip_prefix("storage/") {
                let dst_blob = target_storage.join(sub);
                if !dst_blob.exists() {
                    install_file_idempotent(&src_blob, &dst_blob, false)?;
                }
            }
        }
    }

    // Disarm READY marker first, then remove the staging directory.
    let _ = fs::remove_file(&ready_path);
    fs::remove_dir_all(&pending_dir).context("Failed cleaning .pending_restore after apply")?;
    tracing::info!(
        data_dir = %data_dir.display(),
        "Applied staged workspace backup restore cleanly"
    );
    Ok(true)
}
