//! Supabase storage backend: PostgREST over an RLS-protected `items` table,
//! one row per item, ciphertext only.
//!
//! The `StorageBackend` contract is whole-set (`set` replaces the partition),
//! but writing the whole set would rewrite every row and fan out one Realtime
//! event per item to every subscriber. Instead each partition keeps a snapshot
//! of the plaintext last seen on the server and `set` sends only the
//! difference: upserts for new/changed items, deletes for removed ones.
//!
//! Side effect worth knowing: concurrent writers now conflict per item rather
//! than per set. If another device edits item 5 between our `get` and `set`
//! and we did not touch item 5, their edit survives (the whole-set backend
//! would have overwritten it). Two writers editing the *same* item is still
//! last-writer-wins.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use taskbook_common::StorageItem;

use super::StorageBackend;
use crate::config::SupabaseConfig;
use crate::credentials::Credentials;
use crate::error::{Result, TaskbookError};
use crate::supabase::codec;
use crate::supabase::rest::{RestClient, UpsertRow};
use crate::supabase::session::SessionManager;

/// Canonical plaintext per item key, as last known on the server.
type Snapshot = HashMap<String, Vec<u8>>;

pub struct SupabaseStorage {
    rest: RestClient,
    encryption_key: [u8; 32],
    /// `[active, archived]`; `None` until first read, and after a failed write.
    snapshots: Mutex<[Option<Snapshot>; 2]>,
}

impl SupabaseStorage {
    pub fn new(cfg: &SupabaseConfig) -> Result<Self> {
        let creds = Credentials::load()?.ok_or_else(|| {
            TaskbookError::Auth("not logged in — run `tb --login --supabase-url ...` first".into())
        })?;
        let encryption_key = creds.encryption_key_bytes()?;
        let session = Arc::new(SessionManager::from_credentials(cfg)?);
        Ok(Self {
            rest: RestClient::new(cfg, session),
            encryption_key,
            snapshots: Mutex::new([None, None]),
        })
    }

    fn snapshots(&self) -> std::sync::MutexGuard<'_, [Option<Snapshot>; 2]> {
        self.snapshots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self, archived: bool) -> Result<HashMap<String, StorageItem>> {
        let rows = self.rest.list(archived)?;
        let mut items = HashMap::with_capacity(rows.len());
        let mut snap = Snapshot::with_capacity(rows.len());
        for row in rows {
            let item = codec::decrypt(&self.encryption_key, &row.data, &row.nonce)?;
            snap.insert(row.item_key.clone(), canonical(&item)?);
            items.insert(row.item_key, item);
        }
        self.snapshots()[archived as usize] = Some(snap);
        Ok(items)
    }

    fn write(&self, archived: bool, data: &HashMap<String, StorageItem>) -> Result<()> {
        if self.snapshots()[archived as usize].is_none() {
            // Never read this partition: load it so the diff has a base and
            // `set` keeps replace-all semantics (e.g. `tb --migrate`).
            self.read(archived)?;
        }

        let next: Snapshot = data
            .iter()
            .map(|(k, v)| Ok((k.clone(), canonical(v)?)))
            .collect::<Result<_>>()?;

        let (upsert_keys, delete_keys) = {
            let snaps = self.snapshots();
            let base = snaps[archived as usize].as_ref().expect("loaded above");
            let (u, d) = diff(base, &next);
            (
                u.into_iter().map(str::to_string).collect::<Vec<_>>(),
                d.into_iter().map(str::to_string).collect::<Vec<_>>(),
            )
        };

        let user_id = self.rest.session().user_id().to_string();
        let result = (|| {
            if !upsert_keys.is_empty() {
                let rows = upsert_keys
                    .iter()
                    .map(|k| {
                        let (data_b64, nonce_b64) = codec::encrypt(&self.encryption_key, &data[k])?;
                        Ok(UpsertRow {
                            user_id: &user_id,
                            item_key: k,
                            archived,
                            data: data_b64,
                            nonce: nonce_b64,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                self.rest.upsert(&rows)?;
            }
            if !delete_keys.is_empty() {
                let keys: Vec<&str> = delete_keys.iter().map(String::as_str).collect();
                self.rest.delete(archived, &keys)?;
            }
            Ok(())
        })();

        // On failure the server may hold a partial write; drop the snapshot
        // so the next write re-reads instead of diffing against a guess.
        self.snapshots()[archived as usize] = match result {
            Ok(()) => Some(next),
            Err(_) => None,
        };
        result
    }
}

impl StorageBackend for SupabaseStorage {
    fn get(&self) -> Result<HashMap<String, StorageItem>> {
        self.read(false)
    }

    fn get_archive(&self) -> Result<HashMap<String, StorageItem>> {
        self.read(true)
    }

    fn set(&self, data: &HashMap<String, StorageItem>) -> Result<()> {
        self.write(false, data)
    }

    fn set_archive(&self, data: &HashMap<String, StorageItem>) -> Result<()> {
        self.write(true, data)
    }
}

/// Plaintext bytes used for change detection. Ciphertext can't be compared
/// (fresh nonce per encryption); serde emits struct fields in declaration
/// order, so equal items serialize identically.
fn canonical(item: &StorageItem) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(item)?)
}

/// Keys to upsert (new or changed) and keys to delete (gone), both sorted.
fn diff<'a>(base: &'a Snapshot, next: &'a Snapshot) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut upserts: Vec<&str> = next
        .iter()
        .filter(|(k, v)| base.get(*k) != Some(*v))
        .map(|(k, _)| k.as_str())
        .collect();
    let mut deletes: Vec<&str> = base
        .keys()
        .filter(|k| !next.contains_key(*k))
        .map(String::as_str)
        .collect();
    upserts.sort_unstable();
    deletes.sort_unstable();
    (upserts, deletes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(pairs: &[(&str, &str)]) -> Snapshot {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn diff_sends_only_changes() {
        let base = snap(&[("1", "a"), ("2", "b"), ("3", "c")]);
        let next = snap(&[("1", "a"), ("2", "B"), ("4", "d")]);
        let (u, d) = diff(&base, &next);
        assert_eq!(u, vec!["2", "4"]);
        assert_eq!(d, vec!["3"]);
    }

    #[test]
    fn diff_noop_when_unchanged() {
        let base = snap(&[("1", "a")]);
        let same = base.clone();
        let (u, d) = diff(&base, &same);
        assert!(u.is_empty() && d.is_empty());
    }

    #[test]
    fn canonical_is_stable_for_equal_items() {
        use taskbook_common::Task;
        let a = StorageItem::Task(Task::new(1, "x".into(), vec!["b".into()], 2));
        let b = a.clone();
        assert_eq!(canonical(&a).unwrap(), canonical(&b).unwrap());
    }
}
