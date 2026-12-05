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
use crate::credentials::{Credentials, Session, SupabaseSession};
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

    fn from_session(s: &SupabaseSession) -> Self {
        Self {
            access_token: s.token.clone(),
            refresh_token: s.refresh_token.clone(),
            expires_at: s.expires_at,
        }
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
///
/// `stale_disk` is a refresh token this process spent but could not replace
/// on disk (the save after a successful refresh failed). When the file still
/// holds it, the file is behind memory, not ahead of it: memory wins, and the
/// spent token is never replayed.
pub(crate) fn plan_refresh(
    mem: &Tokens,
    disk: &Tokens,
    now: i64,
    rejected: Option<&str>,
    stale_disk: Option<&str>,
) -> RefreshPlan {
    let usable = |t: &Tokens| t.is_fresh(now) && rejected != Some(t.access_token.as_str());
    let rotated_elsewhere =
        disk.refresh_token != mem.refresh_token && stale_disk != Some(disk.refresh_token.as_str());
    if rotated_elsewhere {
        // Rotated elsewhere: our in-memory refresh token is spent.
        if usable(disk) {
            RefreshPlan::Adopt(disk.clone())
        } else {
            RefreshPlan::Refresh(disk.refresh_token.clone())
        }
    } else if usable(mem) {
        RefreshPlan::Adopt(mem.clone())
    } else {
        RefreshPlan::Refresh(mem.refresh_token.clone())
    }
}

pub struct SessionManager {
    auth: AuthClient,
    user_id: String,
    state: Mutex<State>,
}

struct State {
    tokens: Tokens,
    /// Set while the credentials file still holds a refresh token this
    /// process already spent; see [`plan_refresh`].
    stale_disk: Option<String>,
}

impl SessionManager {
    /// Build from the saved credentials for the Supabase backend.
    pub fn from_credentials(cfg: &SupabaseConfig) -> Result<Self> {
        let creds = Credentials::load()?.ok_or_else(|| {
            TaskbookError::Auth("not logged in — run `tb --login --supabase-url ...` first".into())
        })?;
        let session = creds.supabase_session()?;
        Ok(Self {
            auth: AuthClient::new(&cfg.url, &cfg.anon_key),
            user_id: session.user_id.clone(),
            state: Mutex::new(State {
                tokens: Tokens::from_session(session),
                stale_disk: None,
            }),
        })
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// A non-expired access token, refreshing first if it is within the margin.
    pub fn access_token(&self) -> Result<String> {
        {
            let st = self.lock_state();
            if st.tokens.is_fresh(now()) {
                return Ok(st.tokens.access_token.clone());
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
        // The file must still hold this user's Supabase session. If
        // `tb --logout` deleted it or another login replaced it, stop before
        // spending a refresh token: the result could not be persisted, and
        // must not resurrect or clobber the other process's state.
        let Some(mut disk_creds) = disk_creds else {
            return Err(TaskbookError::Auth("logged out in another process".into()));
        };
        let disk = match &disk_creds.session {
            Session::Supabase(s) if s.user_id == self.user_id => Tokens::from_session(s),
            _ => {
                return Err(TaskbookError::Auth(
                    "credentials were replaced by another login — restart tb".into(),
                ))
            }
        };

        let mut st = self.lock_state();
        let plan = plan_refresh(&st.tokens, &disk, now(), rejected, st.stale_disk.as_deref());
        let next = match plan {
            RefreshPlan::Adopt(t) => t,
            RefreshPlan::Refresh(rt) => tokens_from_session(&self.auth.refresh(&rt)?),
        };
        // Once the server has rotated, `next` is the only live session.
        // Commit it to memory before persisting so a failed save cannot leave
        // this process holding the refresh token it just spent.
        st.tokens = next;

        if st.tokens.refresh_token != disk.refresh_token {
            if let Session::Supabase(s) = &mut disk_creds.session {
                s.token = st.tokens.access_token.clone();
                s.refresh_token = st.tokens.refresh_token.clone();
                s.expires_at = st.tokens.expires_at;
            }
            if let Err(e) = disk_creds.save() {
                // Keep the rotated tokens; remember that the file is behind so
                // the next refresh neither replays its token nor adopts it.
                // The save is retried on that refresh.
                st.stale_disk = Some(disk.refresh_token.clone());
                return Err(e);
            }
        }
        // Memory and the file now agree.
        st.stale_disk = None;
        Ok(st.tokens.access_token.clone())
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned lock only means another thread panicked mid-read of a
        // plain struct; the data is still consistent.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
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
        encryption_key,
        session: Session::Supabase(SupabaseSession {
            token: session.access_token.clone(),
            refresh_token: session.refresh_token.clone(),
            expires_at: session.expiry(now()),
            user_id: session.user.id.clone(),
        }),
    }
}

fn tokens_from_session(s: &AuthSession) -> Tokens {
    Tokens {
        access_token: s.access_token.clone(),
        refresh_token: s.refresh_token.clone(),
        expires_at: s.expiry(now()),
    }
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
        let plan = plan_refresh(&mem, &mem.clone(), 90, None, None);
        assert_eq!(plan, RefreshPlan::Refresh("r1".into()));
    }

    #[test]
    fn adopts_session_rotated_by_another_process() {
        let mem = t("a1", "r1", 100);
        let disk = t("a2", "r2", 5000);
        assert_eq!(
            plan_refresh(&mem, &disk, 90, None, None),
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
            plan_refresh(&mem, &disk, 110, None, None),
            RefreshPlan::Refresh("r2".into())
        );
    }

    #[test]
    fn rejected_token_is_not_adopted_even_if_unexpired() {
        let mem = t("a1", "r1", 5000);
        assert_eq!(
            plan_refresh(&mem, &mem.clone(), 90, Some("a1"), None),
            RefreshPlan::Refresh("r1".into())
        );
        // ...but a different token rotated in by another process is fine.
        let disk = t("a2", "r2", 5000);
        assert_eq!(
            plan_refresh(&mem, &disk, 90, Some("a1"), None),
            RefreshPlan::Adopt(disk)
        );
    }

    #[test]
    fn failed_save_never_replays_the_spent_token() {
        // We spent r1 and rotated to r2, but saving r2 failed, so the file
        // still says r1. Once a2 expires, refresh with r2; r1 is spent and
        // replaying it would revoke the session.
        let mem = t("a2", "r2", 100);
        let disk = t("a1", "r1", 50);
        assert_eq!(
            plan_refresh(&mem, &disk, 90, None, Some("r1")),
            RefreshPlan::Refresh("r2".into())
        );
        // While a2 is still fresh, keep using it.
        let mem = t("a2", "r2", 5000);
        assert_eq!(
            plan_refresh(&mem, &disk, 90, None, Some("r1")),
            RefreshPlan::Adopt(mem)
        );
    }

    #[test]
    fn stale_marker_does_not_hide_a_real_rotation() {
        // The file moved past our stale r1 (another process logged in again
        // or rotated r2 -> r3): that is a genuine rotation; adopt it.
        let mem = t("a2", "r2", 100);
        let disk = t("a3", "r3", 5000);
        assert_eq!(
            plan_refresh(&mem, &disk, 90, None, Some("r1")),
            RefreshPlan::Adopt(disk)
        );
    }

    #[test]
    fn concurrent_caller_adopts_after_first_refresh() {
        // Two threads in this process race into refresh(); the second sees
        // the memory already updated by the first and adopts it.
        let mem = t("a2", "r2", 5000);
        assert_eq!(
            plan_refresh(&mem, &mem.clone(), 90, None, None),
            RefreshPlan::Adopt(mem)
        );
    }
}
