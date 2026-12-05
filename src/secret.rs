//! Encryption at rest for API keys stored in the local database.
//!
//! * AES-256-GCM, a fresh random nonce for every value.
//! * The master key comes from CRAWLBOARD_SECRET (any text, 16+ characters), or from a
//!   random key file (`secret.key`) that is created on first start. The file is kept
//!   in a different folder from the database when one is mounted (see docker-compose.yml).
//! * Honest limit: this protects a copied or synced database file. It cannot protect
//!   against someone who also has the master key.
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

const PREFIX: &str = "enc1:";
static MASTER: OnceLock<[u8; 32]> = OnceLock::new();

/// Settings that must never be stored in clear text.
pub const SECRET_KEYS: &[&str] = &[
    "gemini_key",
    "openrouter_key",
    "nvidia_key",
    "adzuna_app_key",
];

#[derive(Debug, PartialEq)]
pub enum Source {
    Env,
    File(PathBuf),
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn random(n: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).map_err(|e| format!("no secure random source: {e}"))?;
    Ok(buf)
}

/// Choose where the key file lives: CRAWLBOARD_SECRET_DIR, else /app/secrets if it exists
/// (Docker volume), else the data folder.
pub fn key_file(data_dir: &Path) -> PathBuf {
    let dir = std::env::var("CRAWLBOARD_SECRET_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            Path::new("/app/secrets")
                .is_dir()
                .then(|| PathBuf::from("/app/secrets"))
        })
        .unwrap_or_else(|| data_dir.to_path_buf());
    dir.join("secret.key")
}

/// Load (or create) the master key. Never overwrites an existing, unreadable key file.
pub fn init(data_dir: &Path) -> Result<Source, String> {
    if let Ok(text) = std::env::var("CRAWLBOARD_SECRET") {
        let text = text.trim();
        if !text.is_empty() {
            if text.chars().count() < 16 {
                return Err("CRAWLBOARD_SECRET must be at least 16 characters.".into());
            }
            let _ = MASTER.set(Sha256::digest(text.as_bytes()).into());
            return Ok(Source::Env);
        }
    }
    let path = key_file(data_dir);
    let key = if path.exists() {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let bytes = unhex(raw.trim()).filter(|b| b.len() == 32);
        bytes.ok_or_else(|| {
            format!(
                "{} is not a valid key file; refusing to overwrite it. Fix or remove it yourself.",
                path.display()
            )
        })?
    } else {
        let bytes = random(32)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        write_private(&path, &hex(&bytes))?;
        bytes
    };
    let mut k = [0u8; 32];
    k.copy_from_slice(&key);
    let _ = MASTER.set(k);
    Ok(Source::File(path))
}

fn write_private(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    f.write_all(content.as_bytes()).map_err(|e| e.to_string())
}

static UNREADABLE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Remember that a stored secret could not be decrypted (master key changed or lost).
pub fn mark_unreadable(name: &str) {
    if let Ok(mut v) = UNREADABLE.lock()
        && !v.iter().any(|n| n == name)
    {
        v.push(name.to_owned());
    }
}
pub fn clear_unreadable(name: &str) {
    if let Ok(mut v) = UNREADABLE.lock() {
        v.retain(|n| n != name);
    }
}
pub fn unreadable_seen(name: &str) -> bool {
    UNREADABLE
        .lock()
        .map(|v| v.iter().any(|n| n == name))
        .unwrap_or(false)
}

pub fn is_encrypted(v: &str) -> bool {
    v.starts_with(PREFIX)
}

/// Encrypt with an explicit key (used by tests and by `encrypt`).
fn seal(key: &[u8; 32], plain: &str) -> Result<String, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    let nonce_bytes = random(12)?;
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plain.as_bytes())
        .map_err(|_| "encryption failed".to_string())?;
    Ok(format!("{PREFIX}{}{}", hex(&nonce_bytes), hex(&ct)))
}

fn open(key: &[u8; 32], sealed: &str) -> Option<String> {
    let raw = unhex(sealed.strip_prefix(PREFIX)?)?;
    if raw.len() < 12 + 16 {
        return None;
    }
    let (nonce, ct) = raw.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let plain = cipher.decrypt(Nonce::from_slice(nonce), ct).ok()?;
    String::from_utf8(plain).ok()
}

/// Encrypt a value for storage. If no master key is loaded (should not happen), refuse.
pub fn encrypt(plain: &str) -> Result<String, String> {
    let key = MASTER.get().ok_or("secret storage is not initialised")?;
    seal(key, plain)
}

/// Decrypt a stored value. Values saved before v0.5.0 are plain text and pass through
/// unchanged (they are re-saved encrypted at start-up). `None` = cannot be decrypted.
pub fn decrypt(stored: &str) -> Option<String> {
    if !is_encrypted(stored) {
        return Some(stored.to_owned());
    }
    open(MASTER.get()?, stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_fresh_nonce() {
        let key = [7u8; 32];
        let a = seal(&key, "AIzaSyExampleKey").unwrap();
        let b = seal(&key, "AIzaSyExampleKey").unwrap();
        assert!(a.starts_with("enc1:") && !a.contains("AIza"));
        assert_ne!(a, b, "nonce must differ each time");
        assert_eq!(open(&key, &a).unwrap(), "AIzaSyExampleKey");
    }

    #[test]
    fn wrong_key_or_tampering_fails() {
        let a = seal(&[1u8; 32], "secret").unwrap();
        assert!(open(&[2u8; 32], &a).is_none());
        let mut t = a.clone();
        let last = t.pop().unwrap();
        t.push(if last == '0' { '1' } else { '0' });
        assert!(open(&[1u8; 32], &t).is_none());
        assert!(open(&[1u8; 32], "enc1:zz").is_none());
        assert!(open(&[1u8; 32], "enc1:").is_none());
    }

    #[test]
    fn legacy_plain_text_passes_through() {
        assert_eq!(
            decrypt("plain-old-value").as_deref(),
            Some("plain-old-value")
        );
    }

    #[test]
    fn hex_helpers() {
        assert_eq!(unhex("00ff10").unwrap(), vec![0, 255, 16]);
        assert!(unhex("abc").is_none() && unhex("zz").is_none());
        assert_eq!(hex(&[0, 255, 16]), "00ff10");
    }
}
