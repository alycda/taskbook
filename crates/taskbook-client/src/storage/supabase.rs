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
use crate::supabase::rest::{ItemRow, RestClient, UpsertRow};
use crate::supabase::session::SessionManager;

/// Canonical plaintext per item key, as last known on the server.
type Snapshot = HashMap<String, Vec<u8>>;

/// The three PostgREST calls the storage layer makes, so the snapshot and
/// diff logic can be tested against an in-memory table.
pub(crate) trait ItemsApi {
    fn list(&self, archived: bool) -> Result<Vec<ItemRow>>;
    fn upsert(&self, rows: &[UpsertRow<'_>]) -> Result<()>;
    fn delete(&self, archived: bool, keys: &[&str]) -> Result<()>;
}

impl ItemsApi for RestClient {
    fn list(&self, archived: bool) -> Result<Vec<ItemRow>> {
        RestClient::list(self, archived)
    }
    fn upsert(&self, rows: &[UpsertRow<'_>]) -> Result<()> {
        RestClient::upsert(self, rows)
    }
    fn delete(&self, archived: bool, keys: &[&str]) -> Result<()> {
        RestClient::delete(self, archived, keys)
    }
}

pub struct SupabaseStorage<A: ItemsApi = RestClient> {
    api: A,
    user_id: String,
    encryption_key: [u8; 32],
    /// `[active, archived]`; `None` until first read, and after a failed write.
    snapshots: Mutex<[Option<Snapshot>; 2]>,
}

impl SupabaseStorage<RestClient> {
    pub fn new(cfg: &SupabaseConfig) -> Result<Self> {
        let creds = Credentials::load()?.ok_or_else(|| {
            TaskbookError::Auth("not logged in — run `tb --login --supabase-url ...` first".into())
        })?;
        let encryption_key = creds.encryption_key_bytes()?;
        let session = Arc::new(SessionManager::from_credentials(cfg)?);
        let user_id = session.user_id().to_string();
        Ok(Self::with_api(
            RestClient::new(cfg, session),
            user_id,
            encryption_key,
        ))
    }
}

impl<A: ItemsApi> SupabaseStorage<A> {
    fn with_api(api: A, user_id: String, encryption_key: [u8; 32]) -> Self {
        Self {
            api,
            user_id,
            encryption_key,
            snapshots: Mutex::new([None, None]),
        }
    }

    fn snapshots(&self) -> std::sync::MutexGuard<'_, [Option<Snapshot>; 2]> {
        self.snapshots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self, archived: bool) -> Result<HashMap<String, StorageItem>> {
        let rows = self.api.list(archived)?;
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

        let user_id = self.user_id.as_str();
        let result = (|| {
            if !upsert_keys.is_empty() {
                let rows = upsert_keys
                    .iter()
                    .map(|k| {
                        let (data_b64, nonce_b64) = codec::encrypt(&self.encryption_key, &data[k])?;
                        Ok(UpsertRow {
                            user_id,
                            item_key: k,
                            archived,
                            data: data_b64,
                            nonce: nonce_b64,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                self.api.upsert(&rows)?;
            }
            if !delete_keys.is_empty() {
                let keys: Vec<&str> = delete_keys.iter().map(String::as_str).collect();
                self.api.delete(archived, &keys)?;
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

impl<A: ItemsApi> StorageBackend for SupabaseStorage<A> {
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

    /// In-memory `items` table that records every call.
    #[derive(Default)]
    struct FakeApi {
        rows: Mutex<HashMap<(bool, String), (String, String)>>,
        calls: Mutex<Vec<String>>,
        fail_upsert: std::sync::atomic::AtomicBool,
    }

    impl FakeApi {
        fn take_calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
        fn keys(&self, archived: bool) -> Vec<String> {
            let mut k: Vec<String> = self
                .rows
                .lock()
                .unwrap()
                .keys()
                .filter(|(a, _)| *a == archived)
                .map(|(_, k)| k.clone())
                .collect();
            k.sort();
            k
        }
    }

    impl ItemsApi for &FakeApi {
        fn list(&self, archived: bool) -> Result<Vec<ItemRow>> {
            self.calls.lock().unwrap().push(format!("list {archived}"));
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|((a, _), _)| *a == archived)
                .map(|((a, k), (data, nonce))| ItemRow {
                    id: format!("id-{k}"),
                    item_key: k.clone(),
                    archived: *a,
                    data: data.clone(),
                    nonce: nonce.clone(),
                })
                .collect())
        }
        fn upsert(&self, rows: &[UpsertRow<'_>]) -> Result<()> {
            let mut keys: Vec<&str> = rows.iter().map(|r| r.item_key).collect();
            keys.sort_unstable();
            self.calls
                .lock()
                .unwrap()
                .push(format!("upsert {}", keys.join(",")));
            if self.fail_upsert.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(TaskbookError::General("injected upsert failure".into()));
            }
            let mut table = self.rows.lock().unwrap();
            for r in rows {
                assert_eq!(r.user_id, "user-1");
                table.insert(
                    (r.archived, r.item_key.to_string()),
                    (r.data.clone(), r.nonce.clone()),
                );
            }
            Ok(())
        }
        fn delete(&self, archived: bool, keys: &[&str]) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("delete {archived} {}", keys.join(",")));
            let mut table = self.rows.lock().unwrap();
            for k in keys {
                table.remove(&(archived, k.to_string()));
            }
            Ok(())
        }
    }

    const KEY: [u8; 32] = [7; 32];

    fn task(id: u64, desc: &str) -> StorageItem {
        use taskbook_common::Task;
        StorageItem::Task(Task::new(id, desc.into(), vec!["b".into()], 1))
    }

    fn items(list: &[(u64, &str)]) -> HashMap<String, StorageItem> {
        list.iter()
            .map(|(id, d)| (id.to_string(), task(*id, d)))
            .collect()
    }

    /// Pick items out of a fixture. `Task::new` stamps the current time, so
    /// tests build each item once and clone it rather than re-creating it.
    fn pick(all: &HashMap<String, StorageItem>, keys: &[&str]) -> HashMap<String, StorageItem> {
        keys.iter()
            .map(|k| (k.to_string(), all[*k].clone()))
            .collect()
    }

    /// A fake table holding `data` in the active partition.
    fn seeded(data: &HashMap<String, StorageItem>) -> FakeApi {
        let api = FakeApi::default();
        for (k, item) in data.clone() {
            let (data, nonce) = codec::encrypt(&KEY, &item).unwrap();
            api.rows.lock().unwrap().insert((false, k), (data, nonce));
        }
        api
    }

    fn storage(api: &FakeApi) -> SupabaseStorage<&FakeApi> {
        SupabaseStorage::with_api(api, "user-1".into(), KEY)
    }

    #[test]
    fn first_set_on_unread_partition_replaces_the_server_set() {
        // `tb --migrate` writes without reading first: the result must still
        // be exactly `data`, so rows only on the server are deleted.
        let all = items(&[(1, "a"), (2, "b"), (3, "c")]);
        let api = seeded(&pick(&all, &["1", "2"]));
        let s = storage(&api);
        s.set(&pick(&all, &["2", "3"])).unwrap();
        assert_eq!(
            api.take_calls(),
            vec!["list false", "upsert 3", "delete false 1"]
        );
        assert_eq!(api.keys(false), vec!["2", "3"]);
    }

    #[test]
    fn unchanged_set_writes_nothing() {
        let api = seeded(&items(&[(1, "a"), (2, "b")]));
        let s = storage(&api);
        let current = s.get().unwrap();
        api.take_calls();
        s.set(&current).unwrap();
        assert!(api.take_calls().is_empty());
    }

    #[test]
    fn set_sends_only_the_changed_item() {
        let api = seeded(&items(&[(1, "a"), (2, "b"), (3, "c")]));
        let s = storage(&api);
        let mut current = s.get().unwrap();
        api.take_calls();
        current.insert("2".into(), task(2, "B"));
        s.set(&current).unwrap();
        assert_eq!(api.take_calls(), vec!["upsert 2"]);
    }

    #[test]
    fn failed_write_drops_the_snapshot_so_the_next_write_rereads() {
        let all = items(&[(1, "a"), (2, "b")]);
        let next = pick(&all, &["1", "2"]);
        let api = seeded(&pick(&all, &["1"]));
        let s = storage(&api);
        s.get().unwrap();
        api.fail_upsert
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(s.set(&next).is_err());
        api.fail_upsert
            .store(false, std::sync::atomic::Ordering::SeqCst);
        api.take_calls();

        s.set(&next).unwrap();
        assert_eq!(api.take_calls(), vec!["list false", "upsert 2"]);
    }

    #[test]
    fn successful_write_updates_the_snapshot() {
        let all = items(&[(1, "a"), (2, "b")]);
        let api = seeded(&pick(&all, &["1"]));
        let s = storage(&api);
        let next = all.clone();
        s.set(&next).unwrap();
        api.take_calls();
        // Same set again: no re-list, no writes.
        s.set(&next).unwrap();
        assert!(api.take_calls().is_empty());
    }

    #[test]
    fn partitions_are_diffed_independently() {
        let api = seeded(&items(&[(1, "a")]));
        let s = storage(&api);
        s.set_archive(&items(&[(9, "old")])).unwrap();
        assert_eq!(api.take_calls(), vec!["list true", "upsert 9"]);
        assert_eq!(api.keys(false), vec!["1"]);
        assert_eq!(api.keys(true), vec!["9"]);
    }

    #[test]
    fn canonical_survives_an_encryption_round_trip() {
        // Change detection compares canonical(plaintext read back from the
        // server) with canonical(item as edited). If decrypting changed the
        // serialization, every row would look changed on every write.
        use taskbook_common::Note;
        let samples = [
            task(1, "x"),
            StorageItem::Note(Note::new_with_body(
                2,
                "title".into(),
                Some("body\nline".into()),
                vec!["b".into(), "c".into()],
            )),
        ];
        for item in samples {
            let (data, nonce) = codec::encrypt(&KEY, &item).unwrap();
            let back = codec::decrypt(&KEY, &data, &nonce).unwrap();
            assert_eq!(canonical(&back).unwrap(), canonical(&item).unwrap());
        }
    }

    #[test]
    fn canonical_is_stable_for_equal_items() {
        use taskbook_common::Task;
        let a = StorageItem::Task(Task::new(1, "x".into(), vec!["b".into()], 2));
        let b = a.clone();
        assert_eq!(canonical(&a).unwrap(), canonical(&b).unwrap());
    }
}
