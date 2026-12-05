//! Supabase session lifecycle: hands out a fresh access token, refreshing it
//! via the refresh-token grant when it is near expiry or was rejected.
//!
//! GoTrue refresh tokens rotate and are single use: replaying a spent one
//! outside the server's reuse interval (10s by default) is treated as token
//! theft and revokes the whole session. Several `tb` processes (a long-running
//! TUI, one-shot CLI calls, the MCP server) share `credentials.json`, so a
//! process must never refresh with a token another process already spent.
//! Every refresh therefore runs under an exclusive lock on a sibling lock file
//! and first re-reads the credentials file, adopting a session another
//! process already rotated in rather than refreshing again.

use std::fs::File;
use std::sync::Mutex;

use fs2::FileExt;

use super::auth::{AuthClient, AuthSession};
use crate::config::SupabaseConfig;
use crate::credentials::Credentials;
use crate::error::{Result, TaskbookError};

/// Refresh this many seconds before the access token's `exp`.
const REFRESH_MARGIN_SECS: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
}

impl Tokens {
    fn is_fresh(&self, now: i64) -> bool {
        self.expires_at - now > REFRESH_MARGIN_SECS
    }

    fn from_credentials(c: &Credentials) -> Option<Self> {
        Some(Self {
            access_token: c.token.clone(),
            refresh_token: c.refresh_token.clone()?,
            expires_at: c.expires_at.unwrap_or(0),
        })
    }
}

/// What to do once the lock is held and the file has been re-read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RefreshPlan {
    /// Another process already rotated the session; its access token is usable.
    Adopt(Tokens),
    /// Spend this refresh token.
    Refresh(String),
}

/// Decide between adopting the on-disk session and spending a refresh token.
///
/// `rejected` is an access token the server just answered 401 for; a session
/// carrying that token is never adopted even if its `expires_at` looks fresh.
pub(crate) fn plan_refresh(
    mem: &Tokens,
    disk: Option<&Tokens>,
    now: i64,
    rejected: Option<&str>,
) -> RefreshPlan {
    let usable = |t: &Tokens| t.is_fresh(now) && rejected != Some(t.access_token.as_str());
    match disk {
        Some(d) if d.refresh_token != mem.refresh_token => {
            // Rotated elsewhere: our in-memory refresh token is spent.
            if usable(d) {
                RefreshPlan::Adopt(d.clone())
            } else {
                RefreshPlan::Refresh(d.refresh_token.clone())
            }
        }
        _ if usable(mem) => RefreshPlan::Adopt(mem.clone()),
        _ => RefreshPlan::Refresh(mem.refresh_token.clone()),
    }
}

pub struct SessionManager {
    auth: AuthClient,
    user_id: String,
    tokens: Mutex<Tokens>,
}

impl SessionManager {
    /// Build from the saved credentials for the Supabase backend.
    pub fn from_credentials(cfg: &SupabaseConfig) -> Result<Self> {
        let creds = Credentials::load()?.ok_or_else(|| {
            TaskbookError::Auth("not logged in — run `tb --login --supabase-url ...` first".into())
        })?;
        let user_id = creds.user_id.clone().ok_or_else(|| {
            TaskbookError::Auth(
                "saved credentials are not a Supabase session — run `tb --login`".into(),
            )
        })?;
        let tokens = Tokens::from_credentials(&creds).ok_or_else(|| {
            TaskbookError::Auth("saved credentials have no refresh token — run `tb --login`".into())
        })?;
        Ok(Self {
            auth: AuthClient::new(&cfg.url, &cfg.anon_key),
            user_id,
            tokens: Mutex::new(tokens),
        })
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// A non-expired access token, refreshing first if it is within the margin.
    pub fn access_token(&self) -> Result<String> {
        {
            let t = self.lock_tokens();
            if t.is_fresh(now()) {
                return Ok(t.access_token.clone());
            }
        }
        self.refresh(None)
    }

    /// Replace a token the server rejected (HTTP 401).
    pub fn refresh_rejected(&self, rejected: &str) -> Result<String> {
        self.refresh(Some(rejected))
    }

    fn refresh(&self, rejected: Option<&str>) -> Result<String> {
        let _lock = lock_credentials()?;
        let disk_creds = Credentials::load()?;
        let disk = disk_creds.as_ref().and_then(Tokens::from_credentials);

        let mut mem = self.lock_tokens();
        let plan = plan_refresh(&mem, disk.as_ref(), now(), rejected);
        let next = match plan {
            RefreshPlan::Adopt(t) => t,
            RefreshPlan::Refresh(rt) => {
                let session = self.auth.refresh(&rt)?;
                let t = tokens_from_session(&session);
                persist(disk_creds, &t)?;
                t
            }
        };
        *mem = next;
        Ok(mem.access_token.clone())
    }

    fn lock_tokens(&self) -> std::sync::MutexGuard<'_, Tokens> {
        // A poisoned lock only means another thread panicked mid-read of a
        // plain struct; the data is still consistent.
        self.tokens.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Build the credentials record for a freshly obtained Supabase session.
pub fn credentials_for(
    project_url: &str,
    session: &AuthSession,
    encryption_key: String,
) -> Credentials {
    Credentials {
        server_url: project_url.to_string(),
        token: session.access_token.clone(),
        encryption_key,
        refresh_token: Some(session.refresh_token.clone()),
        expires_at: Some(session.expiry(now())),
        user_id: Some(session.user.id.clone()),
    }
}

fn tokens_from_session(s: &AuthSession) -> Tokens {
    Tokens {
        access_token: s.access_token.clone(),
        refresh_token: s.refresh_token.clone(),
        expires_at: s.expiry(now()),
    }
}

fn persist(disk: Option<Credentials>, t: &Tokens) -> Result<()> {
    // The file must exist (we loaded from it at startup); if it was deleted
    // by `tb --logout` meanwhile, don't resurrect the session.
    let Some(mut creds) = disk else {
        return Err(TaskbookError::Auth("logged out in another process".into()));
    };
    creds.token = t.access_token.clone();
    creds.refresh_token = Some(t.refresh_token.clone());
    creds.expires_at = Some(t.expires_at);
    creds.save()
}

/// Exclusive advisory lock serializing refreshes across `tb` processes.
fn lock_credentials() -> Result<File> {
    let path = Credentials::credentials_path()?.with_extension("lock");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let f = File::create(&path)?;
    f.lock_exclusive()?;
    Ok(f)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(access: &str, refresh: &str, exp: i64) -> Tokens {
        Tokens {
            access_token: access.into(),
            refresh_token: refresh.into(),
            expires_at: exp,
        }
    }

    #[test]
    fn refreshes_own_token_when_disk_unchanged() {
        let mem = t("a1", "r1", 100);
        let plan = plan_refresh(&mem, Some(&mem.clone()), 90, None);
        assert_eq!(plan, RefreshPlan::Refresh("r1".into()));
    }

    #[test]
    fn adopts_session_rotated_by_another_process() {
        let mem = t("a1", "r1", 100);
        let disk = t("a2", "r2", 5000);
        assert_eq!(
            plan_refresh(&mem, Some(&disk), 90, None),
            RefreshPlan::Adopt(disk)
        );
    }

    #[test]
    fn never_replays_spent_refresh_token() {
        // Disk rotated but its access token is also stale: spend the *disk*
        // refresh token, never our spent in-memory one.
        let mem = t("a1", "r1", 100);
        let disk = t("a2", "r2", 120);
        assert_eq!(
            plan_refresh(&mem, Some(&disk), 110, None),
            RefreshPlan::Refresh("r2".into())
        );
    }

    #[test]
    fn rejected_token_is_not_adopted_even_if_unexpired() {
        let mem = t("a1", "r1", 5000);
        assert_eq!(
            plan_refresh(&mem, Some(&mem.clone()), 90, Some("a1")),
            RefreshPlan::Refresh("r1".into())
        );
        // ...but a different token rotated in by another process is fine.
        let disk = t("a2", "r2", 5000);
        assert_eq!(
            plan_refresh(&mem, Some(&disk), 90, Some("a1")),
            RefreshPlan::Adopt(disk)
        );
    }

    #[test]
    fn concurrent_caller_adopts_after_first_refresh() {
        // Two threads in this process race into refresh(); the second sees
        // the memory already updated by the first and adopts it.
        let mem = t("a2", "r2", 5000);
        assert_eq!(
            plan_refresh(&mem, Some(&mem.clone()), 90, None),
            RefreshPlan::Adopt(mem)
        );
    }
}
