//! PostgREST client for the `items` table. Blocking.
//!
//! Rows hold ciphertext only: `data`/`nonce` are base64 text (not `bytea`) so
//! they round-trip identically through PostgREST JSON and Realtime WAL
//! payloads without hex-escape handling.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::session::SessionManager;
use super::{base_url, error_from_response, net_err};
use crate::config::SupabaseConfig;
use crate::error::Result;

/// Supabase's default `db-max-rows`; PostgREST silently truncates past it,
/// so every list call pages explicitly.
const PAGE_SIZE: usize = 1000;
/// Rows per upsert request.
const UPSERT_CHUNK: usize = 500;
/// Keys per `in.(...)` delete filter (keeps the URL well under limits).
const DELETE_CHUNK: usize = 200;

pub const TABLE: &str = "items";
const COLUMNS: &str = "id,item_key,archived,data,nonce";

/// A row as read back from PostgREST or Realtime.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ItemRow {
    pub id: String,
    pub item_key: String,
    pub archived: bool,
    pub data: String,
    pub nonce: String,
}

/// A row to upsert; `id` is server-assigned and stable per (user, archived, key).
#[derive(Debug, Clone, Serialize)]
pub struct UpsertRow<'a> {
    pub user_id: &'a str,
    pub item_key: &'a str,
    pub archived: bool,
    pub data: String,
    pub nonce: String,
}

pub struct RestClient {
    base: String,
    anon_key: String,
    session: Arc<SessionManager>,
    http: reqwest::blocking::Client,
}

impl RestClient {
    pub fn new(cfg: &SupabaseConfig, session: Arc<SessionManager>) -> Self {
        Self {
            base: format!("{}/rest/v1/{TABLE}", base_url(&cfg.url)),
            anon_key: cfg.anon_key.clone(),
            session,
            http: reqwest::blocking::Client::new(),
        }
    }

    pub fn session(&self) -> &Arc<SessionManager> {
        &self.session
    }

    /// Send a request with a fresh bearer token, retrying once with a
    /// refreshed token if PostgREST answers 401 (JWT expired/revoked early).
    fn send(
        &self,
        context: &str,
        build: impl Fn(&reqwest::blocking::Client) -> reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::Response> {
        let mut token = self.session.access_token()?;
        for attempt in 0..2 {
            let resp = build(&self.http)
                .header("apikey", &self.anon_key)
                .bearer_auth(&token)
                .send()
                .map_err(net_err)?;
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                token = self.session.refresh_rejected(&token)?;
                continue;
            }
            if !resp.status().is_success() {
                return Err(error_from_response(resp, context));
            }
            return Ok(resp);
        }
        unreachable!("loop returns on the second attempt")
    }

    /// All rows in one partition (active or archived), paged past `db-max-rows`.
    pub fn list(&self, archived: bool) -> Result<Vec<ItemRow>> {
        let archived_filter = format!("eq.{archived}");
        let mut out = Vec::new();
        loop {
            let offset = out.len().to_string();
            let page: Vec<ItemRow> = self
                .send("failed to fetch items", |c| {
                    c.get(&self.base).query(&[
                        ("select", COLUMNS),
                        ("archived", archived_filter.as_str()),
                        // Stable order is required for limit/offset paging.
                        ("order", "id"),
                        ("limit", &PAGE_SIZE.to_string()),
                        ("offset", offset.as_str()),
                    ])
                })?
                .json()
                .map_err(net_err)?;
            let n = page.len();
            out.extend(page);
            if n < PAGE_SIZE {
                return Ok(out);
            }
        }
    }

    /// One row by primary key (used when a Realtime payload was truncated).
    pub fn get_by_id(&self, id: &str) -> Result<Option<ItemRow>> {
        let id_filter = format!("eq.{id}");
        let rows: Vec<ItemRow> = self
            .send("failed to fetch item", |c| {
                c.get(&self.base)
                    .query(&[("select", COLUMNS), ("id", id_filter.as_str())])
            })?
            .json()
            .map_err(net_err)?;
        Ok(rows.into_iter().next())
    }

    /// `(id, item_key, archived)` for every row — no ciphertext. Used by the
    /// Realtime client to resolve DELETE events, which carry only `id`.
    pub fn list_index(&self) -> Result<Vec<(String, String, bool)>> {
        #[derive(Deserialize)]
        struct IndexRow {
            id: String,
            item_key: String,
            archived: bool,
        }
        let mut out = Vec::new();
        loop {
            let offset = out.len().to_string();
            let page: Vec<IndexRow> = self
                .send("failed to fetch item index", |c| {
                    c.get(&self.base).query(&[
                        ("select", "id,item_key,archived"),
                        ("order", "id"),
                        ("limit", &PAGE_SIZE.to_string()),
                        ("offset", offset.as_str()),
                    ])
                })?
                .json()
                .map_err(net_err)?;
            let n = page.len();
            out.extend(page.into_iter().map(|r| (r.id, r.item_key, r.archived)));
            if n < PAGE_SIZE {
                return Ok(out);
            }
        }
    }

    /// Insert or update rows keyed on `(user_id, archived, item_key)`.
    pub fn upsert(&self, rows: &[UpsertRow<'_>]) -> Result<()> {
        for chunk in rows.chunks(UPSERT_CHUNK) {
            self.send("failed to save items", |c| {
                c.post(&self.base)
                    .query(&[("on_conflict", "user_id,archived,item_key")])
                    .header("Prefer", "resolution=merge-duplicates,return=minimal")
                    .json(chunk)
            })?;
        }
        Ok(())
    }

    /// Delete rows by key within one partition.
    pub fn delete(&self, archived: bool, keys: &[&str]) -> Result<()> {
        let archived_filter = format!("eq.{archived}");
        for chunk in keys.chunks(DELETE_CHUNK) {
            let in_filter = in_list(chunk);
            self.send("failed to delete items", |c| {
                c.delete(&self.base).query(&[
                    ("archived", archived_filter.as_str()),
                    ("item_key", in_filter.as_str()),
                ])
            })?;
        }
        Ok(())
    }
}

/// PostgREST `in.(...)` filter with every value double-quoted, escaping `"`
/// and `\` so keys containing `,` `(` `)` cannot break out of the list.
fn in_list(values: &[&str]) -> String {
    let quoted: Vec<String> = values
        .iter()
        .map(|v| format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("in.({})", quoted.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_list_quotes_and_escapes() {
        assert_eq!(in_list(&["1", "22"]), r#"in.("1","22")"#);
        assert_eq!(in_list(&[r#"a,b"c\d"#]), r#"in.("a,b\"c\\d")"#);
    }

    #[test]
    fn upsert_row_serializes_postgrest_columns() {
        let row = UpsertRow {
            user_id: "u",
            item_key: "7",
            archived: true,
            data: "ZGF0YQ==".into(),
            nonce: "bm9uY2U=".into(),
        };
        let v = serde_json::to_value(&row).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"user_id":"u","item_key":"7","archived":true,"data":"ZGF0YQ==","nonce":"bm9uY2U="})
        );
    }
}
