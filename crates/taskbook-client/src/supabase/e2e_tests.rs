//! End-to-end check against a real Supabase stack (Auth + PostgREST +
//! Realtime), driving the `tb` binary as separate devices/users.
//!
//! Ignored by default. Prerequisites: the schema in
//! `supabase/migrations/` applied, then three homes prepared with the `tb`
//! binary:
//!
//! - `TB_E2E_HOME_A`: user A, registered (`tb --register --supabase-url ...`)
//! - `TB_E2E_HOME_B`: user A on a second device (`tb --login ... --key <A's key>`)
//! - `TB_E2E_HOME_C`: user C, a different account
//!
//! ```text
//! TB_E2E_URL=http://127.0.0.1:54321 TB_E2E_ANON_KEY=... TB_E2E_BIN=target/debug/tb \
//! TB_E2E_HOME_A=... TB_E2E_HOME_B=... TB_E2E_HOME_C=... \
//!   cargo test -p taskbook-client e2e_realtime -- --ignored --nocapture
//! ```
//!
//! The test subscribes as device B (in-process, `HOME` pointed at B) and
//! asserts on the decrypted per-row changes produced by A's and C's writes.

use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::realtime::{self, RemoteChange};
use crate::config::SupabaseConfig;

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k} must be set for the e2e test"))
}

fn tb(home: &str, args: &[&str]) {
    let out = Command::new(env("TB_E2E_BIN"))
        .args(["--cli"])
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("TASKBOOK_DIR")
        .output()
        .expect("run tb");
    assert!(
        out.status.success(),
        "tb {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Collect changes until `quiet` passes with nothing new (or `max` elapses).
fn drain(rx: &mpsc::Receiver<RemoteChange>, quiet: Duration, max: Duration) -> Vec<RemoteChange> {
    let start = Instant::now();
    let mut out = Vec::new();
    while start.elapsed() < max {
        match rx.recv_timeout(quiet) {
            Ok(RemoteChange::Disconnected { reason, .. }) => {
                panic!("realtime disconnected: {reason}")
            }
            Ok(c) => out.push(c),
            Err(_) => break,
        }
    }
    out
}

fn describe(c: &RemoteChange) -> String {
    match c {
        RemoteChange::Upsert {
            archived,
            key,
            item,
        } => {
            format!(
                "upsert archived={archived} key={key} desc={:?}",
                item.description()
            )
        }
        RemoteChange::Delete { archived, key } => format!("delete archived={archived} key={key}"),
        RemoteChange::Resync => "resync".into(),
        RemoteChange::Disconnected { reason, .. } => format!("disconnected {reason}"),
    }
}

#[test]
#[ignore = "needs a live Supabase stack; see module docs"]
fn e2e_realtime_per_row_changes() {
    let (home_a, home_b, home_c) = (
        env("TB_E2E_HOME_A"),
        env("TB_E2E_HOME_B"),
        env("TB_E2E_HOME_C"),
    );
    let cfg = SupabaseConfig {
        url: env("TB_E2E_URL"),
        anon_key: env("TB_E2E_ANON_KEY"),
    };

    // SAFETY-ish: this ignored test runs alone (`--exact`/filtered); nothing
    // else in the process reads HOME concurrently.
    std::env::set_var("HOME", &home_b);
    let (tx, rx) = mpsc::channel();
    let _sub = realtime::subscribe(&cfg, move |c| tx.send(c).is_ok()).expect("subscribe");

    let joined = drain(&rx, Duration::from_secs(10), Duration::from_secs(15));
    assert!(
        matches!(joined.as_slice(), [RemoteChange::Resync]),
        "expected a single resync on join, got {:?}",
        joined.iter().map(describe).collect::<Vec<_>>()
    );

    let step = |label: &str| {
        let got = drain(&rx, Duration::from_secs(3), Duration::from_secs(20));
        println!("[{label}]");
        for c in &got {
            println!("  {}", describe(c));
        }
        got
    };

    // 1. Two creates on device A -> two INSERTs, each decrypted on B.
    tb(&home_a, &["--task", "e2e first"]);
    tb(&home_a, &["--task", "e2e second"]);
    let got = step("create x2");
    let upserts: Vec<_> = got
        .iter()
        .filter_map(|c| match c {
            RemoteChange::Upsert {
                archived: false,
                key,
                item,
            } => Some((key.clone(), item.description().to_string())),
            _ => None,
        })
        .collect();
    assert_eq!(upserts.len(), 2, "{got:?}");
    let first_key = upserts
        .iter()
        .find(|(_, d)| d == "e2e first")
        .expect("first")
        .0
        .clone();

    // 2. Check one task: the diffing backend writes exactly one row, so B
    //    sees exactly one UPDATE (a whole-set PUT would touch both).
    tb(&home_a, &["--check", &first_key]);
    let got = step("check one");
    assert_eq!(got.len(), 1, "only the changed row may be written: {got:?}");
    match &got[0] {
        RemoteChange::Upsert {
            archived: false,
            key,
            item,
        } => {
            assert_eq!(key, &first_key);
            assert!(item.as_task().expect("task").is_complete);
        }
        other => panic!("expected upsert, got {}", describe(other)),
    }

    // 3. Another account's insert and delete: RLS/filters hide the insert;
    //    the delete is delivered (deletes bypass RLS) but its opaque id is
    //    unknown to B, so it must be dropped.
    tb(&home_c, &["--task", "other user"]);
    tb(&home_c, &["--delete", "1"]);
    let got = step("other user");
    assert!(
        got.is_empty(),
        "foreign changes leaked: {:?}",
        got.iter().map(describe).collect::<Vec<_>>()
    );

    // 4. Delete on A moves the item: DELETE in active (resolved via the
    //    id index) + INSERT in archive.
    tb(&home_a, &["--delete", &first_key]);
    let got = step("delete -> archive");
    assert!(
        got.iter().any(
            |c| matches!(c, RemoteChange::Delete { archived: false, key } if *key == first_key)
        ),
        "{got:?}"
    );
    assert!(
        got.iter().any(|c| matches!(c, RemoteChange::Upsert { archived: true, item, .. } if item.description() == "e2e first")),
        "{got:?}"
    );

    // 5. Optional soak (TB_E2E_SOAK_SECS): run with a short GOTRUE_JWT_EXP
    //    to prove the channel survives access-token expiry via `access_token`
    //    pushes. `drain` panics on any Disconnected.
    if let Ok(secs) = std::env::var("TB_E2E_SOAK_SECS") {
        let secs: u64 = secs.parse().expect("TB_E2E_SOAK_SECS is seconds");
        let quiet = drain(&rx, Duration::from_secs(secs), Duration::from_secs(secs));
        assert!(
            quiet.is_empty(),
            "unexpected changes during soak: {quiet:?}"
        );
        tb(&home_a, &["--task", "after soak"]);
        let got = step("after soak");
        assert!(
            got.iter().any(|c| matches!(c, RemoteChange::Upsert { item, .. } if item.description() == "after soak")),
            "channel did not survive token expiry: {got:?}"
        );
    }
}
