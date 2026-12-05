//! Supabase backend: Supabase Auth (GoTrue) for sessions, PostgREST for the
//! `items` table, and Realtime (Phoenix channels) for per-row change feeds.
//!
//! Everything here except [`realtime`] is blocking `reqwest`, matching the
//! rest of the client. Realtime needs a socket + timers, so it runs its own
//! tokio runtime on a dedicated thread and calls back into the blocking code
//! via `spawn_blocking`.

pub mod auth;
pub mod codec;
#[cfg(test)]
mod e2e_tests;
pub mod realtime;
pub mod rest;
pub mod session;

use crate::error::TaskbookError;

/// Map a non-success Supabase response (GoTrue or PostgREST) to a TaskbookError.
///
/// GoTrue errors look like `{"code":400,"error_code":"...","msg":"..."}` (or the
/// legacy OAuth shape `{"error":"...","error_description":"..."}`); PostgREST
/// errors look like `{"code":"42501","message":"...","details":..,"hint":..}`.
pub(crate) fn error_from_response(
    resp: reqwest::blocking::Response,
    context: &str,
) -> TaskbookError {
    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    let detail = extract_error_message(&body).unwrap_or_else(|| context.to_string());
    if status == reqwest::StatusCode::UNAUTHORIZED {
        TaskbookError::Auth(format!(
            "{context}: {detail} (session may have expired — try `tb --login`)"
        ))
    } else {
        TaskbookError::Network(format!("{context}: {detail} (HTTP {})", status.as_u16()))
    }
}

fn extract_error_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    ["msg", "message", "error_description", "error"]
        .iter()
        .find_map(|k| v.get(*k).and_then(|m| m.as_str()).map(str::to_string))
}

pub(crate) fn net_err(e: reqwest::Error) -> TaskbookError {
    TaskbookError::Network(e.to_string())
}

/// Trim a trailing slash so `{base}/rest/v1/...` joins cleanly.
pub(crate) fn base_url(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_gotrue_and_postgrest_errors() {
        assert_eq!(
            extract_error_message(r#"{"code":400,"error_code":"invalid_credentials","msg":"Invalid login credentials"}"#)
                .as_deref(),
            Some("Invalid login credentials")
        );
        assert_eq!(
            extract_error_message(
                r#"{"error":"invalid_grant","error_description":"Refresh Token Not Found"}"#
            )
            .as_deref(),
            Some("Refresh Token Not Found")
        );
        assert_eq!(
            extract_error_message(r#"{"code":"42501","message":"new row violates row-level security policy","details":null,"hint":null}"#)
                .as_deref(),
            Some("new row violates row-level security policy")
        );
        assert_eq!(extract_error_message("<html>bad gateway</html>"), None);
    }
}
