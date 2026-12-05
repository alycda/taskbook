use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::Result;

/// Credentials for server authentication and encryption.
/// Stored at ~/.taskbook/credentials.json
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    /// tb-server URL, or the Supabase project URL for the Supabase backend.
    pub server_url: String,
    /// Bearer token: tb-server session token, or a Supabase access token (JWT).
    pub token: String,
    pub encryption_key: String, // base64-encoded 32-byte key

    /// Supabase only: rotating refresh token (single use).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Supabase only: access token expiry, unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Supabase only: `auth.users.id` of the session owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

impl Credentials {
    pub(crate) fn credentials_path() -> Result<PathBuf> {
        let home = dirs::home_dir().ok_or_else(|| {
            crate::error::TaskbookError::General("could not find home directory".to_string())
        })?;
        Ok(home.join(".taskbook").join("credentials.json"))
    }

    /// Load credentials from disk. Returns None if the file doesn't exist.
    pub fn load() -> Result<Option<Self>> {
        let path = Self::credentials_path()?;
        if !path.exists() {
            return Ok(None);
        }
        let content = fs::read_to_string(&path)?;
        let creds: Credentials = serde_json::from_str(&content)?;
        Ok(Some(creds))
    }

    /// Save credentials to disk with restrictive permissions (0600).
    ///
    /// Written to a sibling temp file (already 0600) and renamed into place,
    /// so concurrent readers never observe a truncated file — token refresh
    /// rewrites this file while other `tb` processes may be reading it.
    pub fn save(&self) -> Result<()> {
        let path = Self::credentials_path()?;
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent)?;
            }
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));

        {
            use std::io::Write;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
        }

        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }

        Ok(())
    }

    /// Delete the credentials file.
    pub fn delete() -> Result<()> {
        let path = Self::credentials_path()?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Decode the encryption key from base64.
    pub fn encryption_key_bytes(&self) -> Result<[u8; 32]> {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.encryption_key)
            .map_err(|e| {
                crate::error::TaskbookError::General(format!("invalid encryption key: {e}"))
            })?;
        if bytes.len() != 32 {
            return Err(crate::error::TaskbookError::General(format!(
                "encryption key must be 32 bytes, got {}",
                bytes.len()
            )));
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        Ok(key)
    }
}
