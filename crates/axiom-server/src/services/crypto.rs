use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use anyhow::{bail, Context};
use argon2::password_hash::rand_core::{OsRng as ArgonOsRng, RngCore};
use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore as _;
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct CryptoService {
    master_key: Zeroizing<[u8; 32]>,
}

impl CryptoService {
    pub fn new(data_dir: &Path) -> anyhow::Result<Self> {
        let env_val = std::env::var("ENCRYPTION_KEY").ok();
        Self::new_with_override(data_dir, env_val.as_deref())
    }

    pub fn new_with_override(data_dir: &Path, env_override: Option<&str>) -> anyhow::Result<Self> {
        let master_key = load_or_create_master_key(data_dir, env_override)?;
        Ok(Self { master_key })
    }

    pub fn from_raw_key_bytes(bytes: [u8; 32]) -> Self {
        Self {
            master_key: Zeroizing::new(bytes),
        }
    }

    pub fn export_master_key_hex(&self) -> Zeroizing<String> {
        Zeroizing::new(hex::encode(self.master_key.as_ref()))
    }

    pub fn jwt_secret(&self) -> Zeroizing<Vec<u8>> {
        if let Ok(env_secret) = std::env::var("JWT_SECRET") {
            let trimmed = env_secret.trim();
            if !trimmed.is_empty() {
                if trimmed.len() >= 16 {
                    return Zeroizing::new(trimmed.as_bytes().to_vec());
                }
                tracing::warn!(
                    "JWT_SECRET env var is shorter than 16 bytes; deriving domain-separated HMAC key"
                );
                let mut mac = <HmacSha256 as Mac>::new_from_slice(self.master_key.as_ref())
                    .expect("HMAC accepts 32-byte key");
                mac.update(b"axiom-jwt-short-env-v1:");
                mac.update(trimmed.as_bytes());
                return Zeroizing::new(mac.finalize().into_bytes().to_vec());
            }
        }
        let mut mac = <HmacSha256 as Mac>::new_from_slice(self.master_key.as_ref())
            .expect("HMAC accepts 32-byte key");
        mac.update(b"axiom-jwt-hs256-v1");
        Zeroizing::new(mac.finalize().into_bytes().to_vec())
    }

    pub fn media_signing_key(&self) -> [u8; 32] {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(self.master_key.as_ref())
            .expect("HMAC accepts 32-byte key");
        mac.update(b"axiom-signed-media-v1");
        let bytes = mac.finalize().into_bytes();
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        out
    }

    /// Encrypts UTF-8 plaintext using AES-256-GCM with a random 12-byte IV.
    /// Format: `base64(iv_12):base64(tag_16):base64(ciphertext)`.
    pub fn encrypt(&self, plaintext: &str) -> anyhow::Result<String> {
        let key = Key::<Aes256Gcm>::from_slice(self.master_key.as_ref());
        let cipher = Aes256Gcm::new(key);

        let mut iv = [0u8; 12];
        OsRng.fill_bytes(&mut iv);
        let nonce = Nonce::from_slice(&iv);

        let encrypted = cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|e| anyhow::anyhow!("AES-256-GCM encryption failed: {e}"))?;

        if encrypted.len() < 16 {
            bail!("Unexpected AES-256-GCM output length");
        }
        let split_at = encrypted.len() - 16;
        let (ct, tag) = encrypted.split_at(split_at);

        Ok(format!(
            "{}:{}:{}",
            B64.encode(iv),
            B64.encode(tag),
            B64.encode(ct)
        ))
    }

    /// Decrypts a `base64(iv_12):base64(tag_16):base64(ciphertext)` payload.
    pub fn decrypt(&self, packed: &str) -> anyhow::Result<String> {
        let parts: Vec<&str> = packed.split(':').collect();
        if parts.len() != 3 {
            bail!("Invalid encrypted payload format (expected iv:tag:ciphertext)");
        }

        let iv = B64.decode(parts[0]).context("Invalid IV base64")?;
        let tag = B64.decode(parts[1]).context("Invalid tag base64")?;
        let ct = B64.decode(parts[2]).context("Invalid ciphertext base64")?;

        if iv.len() != 12 {
            bail!("Invalid IV length: expected 12 bytes, got {}", iv.len());
        }
        if tag.len() != 16 {
            bail!("Invalid GCM tag length: expected 16 bytes, got {}", tag.len());
        }

        let mut combined = Vec::with_capacity(ct.len() + tag.len());
        combined.extend_from_slice(&ct);
        combined.extend_from_slice(&tag);

        let key = Key::<Aes256Gcm>::from_slice(self.master_key.as_ref());
        let cipher = Aes256Gcm::new(key);
        let nonce = Nonce::from_slice(&iv);

        let plaintext = cipher
            .decrypt(nonce, combined.as_slice())
            .map_err(|_| anyhow::anyhow!("AES-256-GCM authentication/decryption failed"))?;

        String::from_utf8(plaintext).context("Decrypted payload is not valid UTF-8")
    }

    pub fn encrypt_opt(&self, plaintext: Option<&str>) -> anyhow::Result<Option<String>> {
        match plaintext {
            Some(s) if !s.is_empty() => Ok(Some(self.encrypt(s)?)),
            _ => Ok(None),
        }
    }

    pub fn decrypt_opt(&self, packed: Option<&str>) -> anyhow::Result<Option<String>> {
        match packed {
            Some(s) if !s.is_empty() => Ok(Some(self.decrypt(s)?)),
            _ => Ok(None),
        }
    }

    pub fn hash_password(password: &str) -> anyhow::Result<String> {
        let salt = SaltString::generate(&mut ArgonOsRng);
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| anyhow::anyhow!("Argon2id password hashing failed: {e}"))?
            .to_string();
        Ok(hash)
    }

    pub fn verify_password(password: &str, phc_hash: &str) -> bool {
        let Ok(parsed) = PasswordHash::new(phc_hash) else {
            return false;
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    }

    pub fn generate_opaque_token() -> String {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        hex::encode(bytes)
    }

    pub fn hash_token(raw_token: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(raw_token.as_bytes());
        hex::encode(hasher.finalize())
    }

    pub fn sign_media_token(&self, sha256: &str, expires_at_unix: i64) -> String {
        let key = self.media_signing_key();
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&key).expect("HMAC accepts 32-byte key");
        mac.update(format!("{sha256}:{expires_at_unix}").as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    pub fn verify_media_token(&self, sha256: &str, expires_at_unix: i64, sig_hex: &str) -> bool {
        if sha256.len() != 64
            || !sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return false;
        }
        if chrono::Utc::now().timestamp() > expires_at_unix {
            return false;
        }
        let Ok(sig_bytes) = hex::decode(sig_hex.trim()) else {
            return false;
        };
        if sig_bytes.len() != 32 {
            return false;
        }

        let key = self.media_signing_key();
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&key).expect("HMAC accepts 32-byte key");
        mac.update(format!("{sha256}:{expires_at_unix}").as_bytes());
        let expected = mac.finalize().into_bytes();

        bool::from(expected.as_slice().ct_eq(sig_bytes.as_slice()))
    }
}

fn parse_env_key(raw: &str) -> [u8; 32] {
    if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        if let Ok(bytes) = hex::decode(raw) {
            if bytes.len() == 32 {
                let mut out = [0u8; 32];
                out.copy_from_slice(&bytes);
                return out;
            }
        }
    }

    if matches!(raw.len(), 43 | 44) {
        for engine in [&B64, &URL_SAFE, &URL_SAFE_NO_PAD] {
            if let Ok(bytes) = engine.decode(raw) {
                if bytes.len() == 32 {
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&bytes);
                    return out;
                }
            }
        }
    }

    if raw.len() == 32 {
        let mut out = [0u8; 32];
        out.copy_from_slice(raw.as_bytes());
        return out;
    }

    tracing::warn!(
        "ENCRYPTION_KEY is not 64-char hex, 32-byte base64, or 32 raw bytes; deriving deterministic SHA-256 key"
    );
    let mut hasher = Sha256::new();
    hasher.update(b"axiom-master-key-env-v1:");
    hasher.update(raw.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn load_or_create_master_key(
    data_dir: &Path,
    env_override: Option<&str>,
) -> anyhow::Result<Zeroizing<[u8; 32]>> {
    if let Some(env_val) = env_override {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return Ok(Zeroizing::new(parse_env_key(trimmed)));
        }
    }

    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("Failed creating data directory {}", data_dir.display()))?;
    let key_path = data_dir.join(".master.key");

    if key_path.exists() {
        let raw_bytes = std::fs::read(&key_path)
            .with_context(|| format!("Failed reading {}", key_path.display()))?;
        if raw_bytes.len() == 32 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&raw_bytes);
            return Ok(Zeroizing::new(out));
        }
        let text = String::from_utf8(raw_bytes)
            .with_context(|| format!("Corrupted non-UTF8 master key at {}", key_path.display()))?;
        let trimmed = text.trim();
        if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            let decoded = hex::decode(trimmed)
                .with_context(|| format!("Invalid hex master key at {}", key_path.display()))?;
            if decoded.len() == 32 {
                let mut out = [0u8; 32];
                out.copy_from_slice(&decoded);
                return Ok(Zeroizing::new(out));
            }
        }
        bail!(
            "Invalid master key format in {} (expected 64-char hex or 32 raw bytes); refusing to overwrite",
            key_path.display()
        );
    }

    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(key.as_mut());
    let hex_key = Zeroizing::new(format!("{}\n", hex::encode(key.as_ref())));

    let tmp_path = data_dir.join(format!(".master.key.tmp.{}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| format!("Failed creating temp key file {}", tmp_path.display()))?;
        f.write_all(hex_key.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp_path, &key_path)?;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("Failed creating temp key file {}", tmp_path.display()))?;
        f.write_all(hex_key.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp_path, &key_path)?;
    }

    Ok(key)
}
