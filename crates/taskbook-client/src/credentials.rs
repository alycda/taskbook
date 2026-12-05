use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::Result;

/// Credentials for server authentication and encryption.
/// Stored at ~/.taskbook/credentials.json
///
/// The session fields depend on the backend and are flattened next to the
/// common ones, so the file format is unchanged from before `Session`
/// existed:
///
/// ```json
/// {"server_url": "...", "encryption_key": "...", "token": "..."}                       // tb-server
/// {"server_url": "...", "encryption_key": "...", "token": "...",
///  "refresh_token": "...", "expires_at": 1796456757, "user_id": "..."}                 // Supabase
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Credentials {
    /// tb-server URL, or the Supabase project URL for the Supabase backend.
    pub server_url: String,
    pub encryption_key: String, // base64-encoded 32-byte key
    #[serde(flatten)]
    pub session: Session,
}

/// Backend-specific session. Untagged: variants are tried in order, so the
/// one with more required fields must come first.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Session {
    Supabase(SupabaseSession),
    Server(ServerSession),
}

/// tb-server opaque session token.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerSession {
    pub token: String,
}

/// Supabase Auth session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupabaseSession {
    /// Access token (JWT).
    pub token: String,
    /// Rotating, single-use refresh token.
    pub refresh_token: String,
    /// Access token expiry, unix seconds.
    pub expires_at: i64,
    /// `auth.users.id` of the session owner.
    pub user_id: String,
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

    /// The tb-server token, or an auth error if these are Supabase credentials.
    pub fn server_token(&self) -> Result<&str> {
        match &self.session {
            Session::Server(s) => Ok(&s.token),
            Session::Supabase(_) => Err(crate::error::TaskbookError::Auth(
                "saved credentials are for Supabase, not tb-server — run `tb --login --server ...`"
                    .into(),
            )),
        }
    }

    /// The Supabase session, or an auth error if these are tb-server credentials.
    pub fn supabase_session(&self) -> Result<&SupabaseSession> {
        match &self.session {
            Session::Supabase(s) => Ok(s),
            Session::Server(_) => Err(crate::error::TaskbookError::Auth(
                "saved credentials are for tb-server, not Supabase — run `tb --login --supabase-url ...`".into(),
            )),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_server_credentials_load_unchanged() {
        let json = r#"{"server_url":"http://tb","token":"t","encryption_key":"k"}"#;
        let c: Credentials = serde_json::from_str(json).unwrap();
        assert_eq!(
            c.session,
            Session::Server(ServerSession { token: "t".into() })
        );
        assert_eq!(c.server_token().unwrap(), "t");
        assert!(c.supabase_session().is_err());
        // Byte-for-byte same field set on the way back out.
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            serde_json::from_str::<serde_json::Value>(json).unwrap()
        );
    }

    #[test]
    fn supabase_credentials_round_trip() {
        let json = r#"{"server_url":"https://p.supabase.co","token":"jwt","encryption_key":"k",
                       "refresh_token":"r","expires_at":42,"user_id":"u"}"#;
        let c: Credentials = serde_json::from_str(json).unwrap();
        let s = c.supabase_session().unwrap();
        assert_eq!(
            (s.refresh_token.as_str(), s.expires_at, s.user_id.as_str()),
            ("r", 42, "u")
        );
        assert!(c.server_token().is_err());
        assert_eq!(s.token, "jwt");
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            serde_json::from_str::<serde_json::Value>(json).unwrap()
        );
    }

    #[test]
    fn partial_supabase_fields_fall_back_to_server() {
        // Not a valid Supabase session (no user_id): treated as a plain token.
        let json = r#"{"server_url":"x","token":"t","encryption_key":"k","refresh_token":"r"}"#;
        let c: Credentials = serde_json::from_str(json).unwrap();
        assert!(matches!(c.session, Session::Server(_)));
    }
}
