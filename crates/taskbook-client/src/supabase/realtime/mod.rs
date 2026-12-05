//! Realtime `postgres_changes` feed for the `items` table, replacing the
//! tb-server SSE "something changed, refetch everything" notification with
//! per-row changes: each event carries the row, so the consumer decrypts one
//! item instead of re-reading the whole set.
//!
//! Runs on its own thread with a current-thread tokio runtime (socket,
//! heartbeat and reconnect timers); blocking PostgREST/Auth calls are moved
//! to `spawn_blocking`. Output goes through a plain callback so the TUI's
//! std `mpsc` event loop stays as is.
//!
//! DELETE handling: Realtime cannot filter DELETE events and does not apply
//! RLS to them, and under RLS the `old_record` holds only the primary key.
//! The table's primary key is therefore an opaque uuid (other users' deletes
//! reveal nothing), and this module keeps an `id -> (archived, item_key)`
//! index, seeded on every join and maintained from INSERT/UPDATE events, to
//! resolve the deletes that are ours and ignore the rest.

pub mod client;
pub mod protocol;

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::Value;
use taskbook_common::StorageItem;
use tokio::sync::mpsc;

use self::client::{ChannelConfig, ChannelEvent, TokenSource};
use self::protocol::{ChangeType, PostgresChange, PostgresChangesFilter};
use super::codec;
use super::rest::{ItemRow, RestClient, TABLE};
use super::session::SessionManager;
use crate::config::SupabaseConfig;
use crate::credentials::Credentials;
use crate::error::{Result, TaskbookError};

/// One remote change, already decrypted.
#[derive(Debug, Clone)]
pub enum RemoteChange {
    Upsert {
        archived: bool,
        key: String,
        item: Box<StorageItem>,
    },
    Delete {
        archived: bool,
        key: String,
    },
    /// (Re)subscribed: changes may have been missed, reload everything.
    Resync,
    /// Connection lost; retrying after `retry_in`.
    Disconnected {
        reason: String,
        retry_in: Duration,
    },
}

/// Handle to the realtime thread. Dropping it does not stop the thread; the
/// thread stops on its own once `emit` returns `false`.
pub struct Subscription {
    _thread: thread::JoinHandle<()>,
}

/// Subscribe to the current user's items. `emit` is called from the realtime
/// thread for every change and should return `false` once nobody listens.
pub fn subscribe<F>(cfg: &SupabaseConfig, emit: F) -> Result<Subscription>
where
    F: FnMut(RemoteChange) -> bool + Send + 'static,
{
    let creds = Credentials::load()?.ok_or_else(|| TaskbookError::Auth("not logged in".into()))?;
    let key = creds.encryption_key_bytes()?;
    let session = Arc::new(SessionManager::from_credentials(cfg)?);
    let rest = Arc::new(RestClient::new(cfg, Arc::clone(&session)));
    let channel = ChannelConfig {
        url: client::websocket_url(&cfg.url, &cfg.anon_key),
        topic: "realtime:taskbook-items".into(),
        bindings: bindings(session.user_id()),
        heartbeat_interval: client::HEARTBEAT_INTERVAL,
        join_timeout: client::JOIN_TIMEOUT,
    };

    let handle = thread::Builder::new()
        .name("tb-realtime".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            rt.block_on(async move {
                let (tx, rx) = mpsc::unbounded_channel();
                let socket = tokio::spawn(client::run(channel, SessionTokens(session), tx));
                consume(rx, Arc::new(BlockingRest(rest)), key, emit).await;
                socket.abort();
            });
        })
        .map_err(|e| TaskbookError::General(format!("failed to start realtime thread: {e}")))?;
    Ok(Subscription { _thread: handle })
}

/// INSERT/UPDATE filtered to our rows server-side; DELETE can't be filtered.
fn bindings(user_id: &str) -> Vec<PostgresChangesFilter> {
    let own = Some(format!("user_id=eq.{user_id}"));
    let b = |event: &str, filter: Option<String>| PostgresChangesFilter {
        event: event.into(),
        schema: "public".into(),
        table: TABLE.into(),
        filter,
    };
    vec![
        b("INSERT", own.clone()),
        b("UPDATE", own),
        b("DELETE", None),
    ]
}

struct SessionTokens(Arc<SessionManager>);

impl TokenSource for SessionTokens {
    async fn token(&self) -> std::result::Result<String, String> {
        let s = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || s.access_token())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }
}

/// The two PostgREST reads the consumer needs, abstracted for tests.
pub(crate) trait RowSource: Send + Sync + 'static {
    fn index(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<(String, String, bool)>>> + Send;
    fn row(&self, id: String) -> impl std::future::Future<Output = Result<Option<ItemRow>>> + Send;
}

struct BlockingRest(Arc<RestClient>);

impl RowSource for BlockingRest {
    async fn index(&self) -> Result<Vec<(String, String, bool)>> {
        let r = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || r.list_index())
            .await
            .map_err(|e| TaskbookError::General(e.to_string()))?
    }

    async fn row(&self, id: String) -> Result<Option<ItemRow>> {
        let r = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || r.get_by_id(&id))
            .await
            .map_err(|e| TaskbookError::General(e.to_string()))?
    }
}

/// Turn channel events into decrypted `RemoteChange`s.
pub(crate) async fn consume<R: RowSource, F>(
    mut rx: mpsc::UnboundedReceiver<ChannelEvent>,
    rows: Arc<R>,
    key: [u8; 32],
    mut emit: F,
) where
    F: FnMut(RemoteChange) -> bool,
{
    // row id -> (archived, item_key)
    let mut index: HashMap<String, (bool, String)> = HashMap::new();

    while let Some(ev) = rx.recv().await {
        let out: Vec<RemoteChange> = match ev {
            ChannelEvent::Joined => {
                // Seed the DELETE index. On failure keep the old one: deletes
                // for rows created meanwhile are then missed until the next
                // Resync, which the full reload below covers anyway.
                if let Ok(rows) = rows.index().await {
                    index = rows.into_iter().map(|(id, k, a)| (id, (a, k))).collect();
                }
                vec![RemoteChange::Resync]
            }
            ChannelEvent::Disconnected { reason, retry_in } => {
                vec![RemoteChange::Disconnected { reason, retry_in }]
            }
            ChannelEvent::Change(change) => apply_change(&mut index, &*rows, &key, *change).await,
        };
        for change in out {
            if !emit(change) {
                return;
            }
        }
    }
}

async fn apply_change<R: RowSource>(
    index: &mut HashMap<String, (bool, String)>,
    rows: &R,
    key: &[u8; 32],
    change: PostgresChange,
) -> Vec<RemoteChange> {
    let data = change.data;
    if data.schema != "public" || data.table != TABLE {
        return vec![];
    }
    match data.kind {
        ChangeType::Delete => {
            let Some(id) = data.old_record.as_ref().and_then(|r| str_col(r, "id")) else {
                return vec![];
            };
            // Unknown id: another user's row (deletes bypass RLS) or one we never saw.
            match index.remove(&id) {
                Some((archived, key)) => vec![RemoteChange::Delete { archived, key }],
                None => vec![],
            }
        }
        ChangeType::Insert | ChangeType::Update => {
            let Some(record) = data.record else {
                return vec![];
            };
            let Some(id) = str_col(&record, "id") else {
                return vec![];
            };
            let row = match row_from_record(&record) {
                Some(row) => row,
                // Over the 1 MB payload limit Realtime drops columns > 64
                // bytes (our ciphertext); fetch just this row.
                None => match rows.row(id.clone()).await {
                    Ok(Some(row)) => row,
                    _ => return vec![],
                },
            };
            let item = match codec::decrypt(key, &row.data, &row.nonce) {
                Ok(item) => item,
                // Wrong key or corrupt row: skip it rather than kill the feed.
                Err(_) => return vec![],
            };
            let mut out = Vec::with_capacity(2);
            let slot = (row.archived, row.item_key.clone());
            if let Some(prev) = index.insert(id, slot.clone()) {
                if prev != slot {
                    // Row moved partition/key in place (not done by tb itself).
                    out.push(RemoteChange::Delete {
                        archived: prev.0,
                        key: prev.1,
                    });
                }
            }
            out.push(RemoteChange::Upsert {
                archived: row.archived,
                key: row.item_key,
                item: Box::new(item),
            });
            out
        }
    }
}

fn str_col(record: &serde_json::Map<String, Value>, col: &str) -> Option<String> {
    record.get(col).and_then(Value::as_str).map(str::to_string)
}

fn row_from_record(record: &serde_json::Map<String, Value>) -> Option<ItemRow> {
    Some(ItemRow {
        id: str_col(record, "id")?,
        item_key: str_col(record, "item_key")?,
        archived: record.get("archived")?.as_bool()?,
        data: str_col(record, "data")?,
        nonce: str_col(record, "nonce")?,
    })
}

#[cfg(test)]
mod tests;
