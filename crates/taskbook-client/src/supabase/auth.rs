//! Minimal Supabase Auth (GoTrue) client: email/password signup and sign-in,
//! refresh-token grant, logout and user lookup. Blocking.

use serde::{Deserialize, Serialize};

use super::{base_url, error_from_response, net_err};
use crate::error::{Result, TaskbookError};

/// A GoTrue session as returned by `/token` and (with autoconfirm) `/signup`.
#[derive(Debug, Clone, Deserialize)]
pub struct AuthSession {
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: Option<i64>,
    /// Unix seconds. Present on current GoTrue; derived from `expires_in` otherwise.
    #[serde(default)]
    pub expires_at: Option<i64>,
    pub user: AuthUser,
}

impl AuthSession {
    /// Absolute expiry in unix seconds.
    pub fn expiry(&self, now: i64) -> i64 {
        self.expires_at
            .unwrap_or_else(|| now + self.expires_in.unwrap_or(3600))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AuthUser {
    pub id: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub user_metadata: serde_json::Value,
}

/// `/signup` returns a session when email confirmation is disabled, and only
/// the user object when the project requires confirmation.
#[derive(Debug)]
pub enum SignupOutcome {
    Session(AuthSession),
    ConfirmationRequired { email: Option<String> },
}

#[derive(Serialize)]
struct EmailPassword<'a> {
    email: &'a str,
    password: &'a str,
}

#[derive(Serialize)]
struct SignupBody<'a> {
    email: &'a str,
    password: &'a str,
    data: serde_json::Value,
}

#[derive(Serialize)]
struct RefreshBody<'a> {
    refresh_token: &'a str,
}

pub struct AuthClient {
    base: String,
    anon_key: String,
    http: reqwest::blocking::Client,
}

impl AuthClient {
    pub fn new(project_url: &str, anon_key: &str) -> Self {
        Self {
            base: format!("{}/auth/v1", base_url(project_url)),
            anon_key: anon_key.to_string(),
            http: reqwest::blocking::Client::new(),
        }
    }

    pub fn sign_up(
        &self,
        email: &str,
        password: &str,
        username: Option<&str>,
    ) -> Result<SignupOutcome> {
        let data = match username {
            Some(u) => serde_json::json!({ "username": u }),
            None => serde_json::json!({}),
        };
        let resp = self
            .http
            .post(format!("{}/signup", self.base))
            .header("apikey", &self.anon_key)
            .json(&SignupBody {
                email,
                password,
                data,
            })
            .send()
            .map_err(net_err)?;
        if !resp.status().is_success() {
            return Err(error_from_response(resp, "sign-up failed"));
        }
        let body: serde_json::Value = resp.json().map_err(net_err)?;
        if body.get("access_token").is_some() {
            let session = serde_json::from_value(body)?;
            Ok(SignupOutcome::Session(session))
        } else {
            Ok(SignupOutcome::ConfirmationRequired {
                email: body
                    .get("email")
                    .and_then(|e| e.as_str())
                    .map(str::to_string),
            })
        }
    }

    pub fn sign_in_with_password(&self, email: &str, password: &str) -> Result<AuthSession> {
        self.token_grant(
            "password",
            &EmailPassword { email, password },
            "login failed",
        )
    }

    pub fn refresh(&self, refresh_token: &str) -> Result<AuthSession> {
        self.token_grant(
            "refresh_token",
            &RefreshBody { refresh_token },
            "session refresh failed",
        )
    }

    fn token_grant<B: Serialize>(
        &self,
        grant: &str,
        body: &B,
        context: &str,
    ) -> Result<AuthSession> {
        let resp = self
            .http
            .post(format!("{}/token?grant_type={grant}", self.base))
            .header("apikey", &self.anon_key)
            .json(body)
            .send()
            .map_err(net_err)?;
        if !resp.status().is_success() {
            let status = resp.status();
            let err = error_from_response(resp, context);
            // A rejected refresh token (revoked, reused, expired) means the
            // session is gone; surface it as an auth error, not a network one.
            return Err(if status.is_client_error() {
                TaskbookError::Auth(err.to_string())
            } else {
                err
            });
        }
        resp.json::<AuthSession>().map_err(net_err)
    }

    /// Revoke this session's refresh tokens (`scope=local`: this device only).
    pub fn logout(&self, access_token: &str) -> Result<()> {
        let resp = self
            .http
            .post(format!("{}/logout?scope=local", self.base))
            .header("apikey", &self.anon_key)
            .bearer_auth(access_token)
            .send()
            .map_err(net_err)?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(error_from_response(resp, "logout failed"))
        }
    }

    pub fn get_user(&self, access_token: &str) -> Result<AuthUser> {
        let resp = self
            .http
            .get(format!("{}/user", self.base))
            .header("apikey", &self.anon_key)
            .bearer_auth(access_token)
            .send()
            .map_err(net_err)?;
        if resp.status().is_success() {
            resp.json().map_err(net_err)
        } else {
            Err(error_from_response(resp, "failed to get user info"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_deserializes_and_derives_expiry() {
        let json = r#"{
            "access_token": "a", "token_type": "bearer", "expires_in": 3600,
            "refresh_token": "r", "user": { "id": "u1", "email": "x@y.z" }
        }"#;
        let s: AuthSession = serde_json::from_str(json).unwrap();
        assert_eq!(s.expiry(1000), 4600);
        assert_eq!(s.user.id, "u1");

        let json = r#"{"access_token":"a","refresh_token":"r","expires_at":42,"user":{"id":"u"}}"#;
        let s: AuthSession = serde_json::from_str(json).unwrap();
        assert_eq!(s.expiry(1000), 42);
    }
}
