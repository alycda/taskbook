use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use taskbook_common::Task;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::client::{self, ChannelConfig, ChannelEvent, TokenSource};
use super::protocol::{self, PostgresChange};
use super::*;

// ---------- consumer ----------

struct FakeRows {
    index: Vec<(String, String, bool)>,
    rows: HashMap<String, ItemRow>,
    row_calls: AtomicUsize,
}

impl RowSource for FakeRows {
    async fn index(&self) -> Result<Vec<(String, String, bool)>> {
        Ok(self.index.clone())
    }
    async fn row(&self, id: String) -> Result<Option<ItemRow>> {
        self.row_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.rows.get(&id).cloned())
    }
}

fn task(id: u64, desc: &str) -> StorageItem {
    StorageItem::Task(Task::new(id, desc.into(), vec!["My Board".into()], 1))
}

fn change(kind: &str, record: Value, old: Value) -> ChannelEvent {
    let p: PostgresChange = serde_json::from_value(json!({
        "ids": [1],
        "data": {"schema": "public", "table": "items", "type": kind,
                 "commit_timestamp": "2026-12-05T00:00:00Z",
                 "record": record, "old_record": old, "errors": null}
    }))
    .unwrap();
    ChannelEvent::Change(Box::new(p))
}

async fn run_consumer(
    rows: FakeRows,
    key: [u8; 32],
    events: Vec<ChannelEvent>,
) -> Vec<RemoteChange> {
    let (tx, rx) = mpsc::unbounded_channel();
    for e in events {
        tx.send(e).unwrap();
    }
    drop(tx);
    let out = Mutex::new(Vec::new());
    consume(rx, Arc::new(rows), key, |c| {
        out.lock().unwrap().push(c);
        true
    })
    .await;
    out.into_inner().unwrap()
}

#[tokio::test]
async fn insert_decrypts_single_row_and_delete_resolves_via_index() {
    let key = taskbook_common::encryption::generate_key();
    let (d, n) = codec::encrypt(&key, &task(5, "hello")).unwrap();
    let rows = FakeRows {
        index: vec![("row-old".into(), "2".into(), true)],
        rows: HashMap::new(),
        row_calls: AtomicUsize::new(0),
    };
    let out = run_consumer(
        rows,
        key,
        vec![
            ChannelEvent::Joined,
            change(
                "INSERT",
                json!({"id": "row-5", "user_id": "u", "item_key": "5", "archived": false, "data": d, "nonce": n}),
                Value::Null,
            ),
            // Known from the join-time index.
            change("DELETE", Value::Null, json!({"id": "row-old"})),
            // Known from the INSERT above.
            change("DELETE", Value::Null, json!({"id": "row-5"})),
            // Someone else's row: DELETEs bypass RLS and filters.
            change("DELETE", Value::Null, json!({"id": "foreign"})),
        ],
    )
    .await;

    assert!(matches!(out[0], RemoteChange::Resync));
    match &out[1] {
        RemoteChange::Upsert {
            archived,
            key,
            item,
        } => {
            assert!(!archived);
            assert_eq!(key, "5");
            assert_eq!(item.description(), "hello");
        }
        other => panic!("expected upsert, got {other:?}"),
    }
    assert!(matches!(&out[2], RemoteChange::Delete { archived: true, key } if key == "2"));
    assert!(matches!(&out[3], RemoteChange::Delete { archived: false, key } if key == "5"));
    assert_eq!(out.len(), 4, "foreign delete must be ignored: {out:?}");
}

#[tokio::test]
async fn truncated_payload_falls_back_to_single_row_fetch() {
    let key = taskbook_common::encryption::generate_key();
    let (d, n) = codec::encrypt(&key, &task(9, "big")).unwrap();
    let mut rows = HashMap::new();
    rows.insert(
        "row-9".to_string(),
        ItemRow {
            id: "row-9".into(),
            item_key: "9".into(),
            archived: false,
            data: d,
            nonce: n,
        },
    );
    let fake = FakeRows {
        index: vec![],
        rows,
        row_calls: AtomicUsize::new(0),
    };
    // Over 1 MB: data/nonce (> 64 bytes) dropped by Realtime.
    let out = run_consumer(
        fake,
        key,
        vec![change(
            "UPDATE",
            json!({"id": "row-9", "item_key": "9", "archived": false}),
            json!({"id": "row-9"}),
        )],
    )
    .await;
    assert!(matches!(&out[..], [RemoteChange::Upsert { key, .. }] if key == "9"));
}

#[tokio::test]
async fn in_place_partition_move_emits_delete_then_upsert() {
    let key = taskbook_common::encryption::generate_key();
    let (d, n) = codec::encrypt(&key, &task(3, "x")).unwrap();
    let fake = FakeRows {
        index: vec![("row-3".into(), "3".into(), false)],
        rows: HashMap::new(),
        row_calls: AtomicUsize::new(0),
    };
    let out = run_consumer(
        fake,
        key,
        vec![
            ChannelEvent::Joined,
            change(
                "UPDATE",
                json!({"id": "row-3", "item_key": "3", "archived": true, "data": d, "nonce": n}),
                json!({"id": "row-3"}),
            ),
        ],
    )
    .await;
    assert!(matches!(&out[1], RemoteChange::Delete { archived: false, key } if key == "3"));
    assert!(matches!(&out[2], RemoteChange::Upsert { archived: true, key, .. } if key == "3"));
}

#[tokio::test]
async fn undecryptable_row_is_skipped() {
    let key = taskbook_common::encryption::generate_key();
    let other = taskbook_common::encryption::generate_key();
    let (d, n) = codec::encrypt(&other, &task(1, "x")).unwrap();
    let fake = FakeRows {
        index: vec![],
        rows: HashMap::new(),
        row_calls: AtomicUsize::new(0),
    };
    let out = run_consumer(
        fake,
        key,
        vec![change(
            "INSERT",
            json!({"id": "r", "item_key": "1", "archived": false, "data": d, "nonce": n}),
            Value::Null,
        )],
    )
    .await;
    assert!(out.is_empty());
}

// ---------- socket loop against a mock Phoenix server ----------

struct RotatingTokens {
    calls: AtomicUsize,
}

impl TokenSource for RotatingTokens {
    async fn token(&self) -> std::result::Result<String, String> {
        // First connect gets jwt-1; every later call returns jwt-2.
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(if n == 0 { "jwt-1" } else { "jwt-2" }.to_string())
    }
}

fn bindings() -> Vec<protocol::PostgresChangesFilter> {
    super::bindings("u1")
}

fn join_ok_reply(join: &protocol::Message) -> String {
    let server: Vec<Value> = bindings()
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let mut v = serde_json::to_value(b).unwrap();
            v["id"] = json!(1000 + i);
            v
        })
        .collect();
    protocol::Message {
        join_ref: join.join_ref.clone(),
        r#ref: join.r#ref.clone(),
        topic: join.topic.clone(),
        event: "phx_reply".into(),
        payload: json!({"status": "ok", "response": {"postgres_changes": server}}),
    }
    .encode()
}

async fn next_frame<S>(ws: &mut S) -> protocol::Message
where
    S: futures_util::Stream<
            Item = std::result::Result<WsMessage, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(t)))) => return protocol::decode(t.as_str()).unwrap(),
            Ok(Some(Ok(_))) => continue,
            other => panic!("expected a frame, got {other:?}"),
        }
    }
}

async fn next_event(rx: &mut mpsc::UnboundedReceiver<ChannelEvent>) -> ChannelEvent {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("event within 5s")
        .expect("channel open")
}

#[tokio::test]
async fn socket_joins_streams_changes_heartbeats_and_rotates_token() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();

        // 1. join frame
        let join = next_frame(&mut ws).await;
        assert_eq!(join.event, "phx_join");
        assert_eq!(join.topic, "realtime:test");
        assert_eq!(join.join_ref, join.r#ref);
        assert_eq!(join.payload["access_token"], "jwt-1");
        assert_eq!(
            join.payload["config"]["postgres_changes"][2]["event"],
            "DELETE"
        );
        assert!(join.payload["config"]["postgres_changes"][2]
            .get("filter")
            .is_none());
        ws.send(WsMessage::text(join_ok_reply(&join)))
            .await
            .unwrap();

        // 2. a change for our join, and one for a stale join_ref (dropped)
        let change = |jr: &str| {
            protocol::Message {
                join_ref: Some(jr.into()),
                r#ref: None,
                topic: "realtime:test".into(),
                event: "postgres_changes".into(),
                payload: json!({"ids": [1000], "data": {
                    "schema": "public", "table": "items", "type": "INSERT",
                    "record": {"id": "r", "item_key": jr}, "old_record": null, "errors": null}}),
            }
            .encode()
        };
        ws.send(WsMessage::text(change("stale"))).await.unwrap();
        ws.send(WsMessage::text(change(join.join_ref.as_deref().unwrap())))
            .await
            .unwrap();

        // 3. heartbeat -> reply; token rotation follows the heartbeat
        let hb = next_frame(&mut ws).await;
        assert_eq!(hb.topic, "phoenix");
        assert_eq!(hb.event, "heartbeat");
        assert_eq!(hb.join_ref, None);
        ws.send(WsMessage::text(
            protocol::Message {
                join_ref: None,
                r#ref: hb.r#ref.clone(),
                topic: "phoenix".into(),
                event: "phx_reply".into(),
                payload: json!({"status": "ok", "response": {}}),
            }
            .encode(),
        ))
        .await
        .unwrap();
        let at = next_frame(&mut ws).await;
        assert_eq!(at.event, "access_token");
        assert_eq!(at.payload["access_token"], "jwt-2");
        assert_eq!(at.join_ref, join.join_ref);

        // 4. answered heartbeat keeps the socket alive: expect another one
        let hb2 = next_frame(&mut ws).await;
        assert_eq!(hb2.event, "heartbeat");
        ws
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let cfg = ChannelConfig {
        url: format!("ws://{addr}/realtime/v1/websocket?apikey=k&vsn=2.0.0"),
        topic: "realtime:test".into(),
        bindings: bindings(),
        heartbeat_interval: Duration::from_millis(200),
        join_timeout: Duration::from_secs(2),
    };
    let client = tokio::spawn(client::run(
        cfg,
        RotatingTokens {
            calls: AtomicUsize::new(0),
        },
        tx,
    ));

    assert!(matches!(next_event(&mut rx).await, ChannelEvent::Joined));
    match next_event(&mut rx).await {
        ChannelEvent::Change(c) => {
            assert_eq!(
                c.data.record.as_ref().unwrap()["item_key"],
                "1",
                "stale join_ref frame must be dropped"
            );
        }
        other => panic!("expected change, got {other:?}"),
    }

    let _ws = server.await.unwrap();
    drop(rx);
    tokio::time::timeout(Duration::from_secs(2), client)
        .await
        .expect("client stops once the consumer is gone")
        .unwrap();
}

#[tokio::test]
async fn unanswered_heartbeat_reconnects_and_rejoins() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let join = next_frame(&mut ws).await;
            ws.send(WsMessage::text(join_ok_reply(&join)))
                .await
                .unwrap();
            // Swallow heartbeats without replying until the client gives up.
            while let Some(Ok(_)) = ws.next().await {}
        }
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let cfg = ChannelConfig {
        url: format!("ws://{addr}/"),
        topic: "realtime:test".into(),
        bindings: bindings(),
        heartbeat_interval: Duration::from_millis(100),
        join_timeout: Duration::from_secs(2),
    };
    let client = tokio::spawn(client::run(
        cfg,
        RotatingTokens {
            calls: AtomicUsize::new(0),
        },
        tx,
    ));

    assert!(matches!(next_event(&mut rx).await, ChannelEvent::Joined));
    match next_event(&mut rx).await {
        ChannelEvent::Disconnected { reason, retry_in } => {
            assert_eq!(reason, "heartbeat timeout");
            assert_eq!(
                retry_in,
                Duration::from_secs(1),
                "joined connection resets backoff"
            );
        }
        other => panic!("expected disconnect, got {other:?}"),
    }
    // Second connection after the 1s backoff rejoins.
    assert!(matches!(next_event(&mut rx).await, ChannelEvent::Joined));

    drop(rx);
    let _ = tokio::time::timeout(Duration::from_secs(2), client).await;
    server.abort();
}

#[tokio::test]
async fn join_rejection_backs_off() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let join = next_frame(&mut ws).await;
        let reply = protocol::Message {
            join_ref: join.join_ref.clone(),
            r#ref: join.r#ref.clone(),
            topic: join.topic.clone(),
            event: "phx_reply".into(),
            payload: json!({"status": "error", "response": {"reason": "Invalid JWT"}}),
        };
        ws.send(WsMessage::text(reply.encode())).await.unwrap();
        let _ = ws.next().await;
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let cfg = ChannelConfig {
        url: format!("ws://{addr}/"),
        topic: "realtime:test".into(),
        bindings: bindings(),
        heartbeat_interval: Duration::from_secs(30),
        join_timeout: Duration::from_secs(2),
    };
    let client = tokio::spawn(client::run(
        cfg,
        RotatingTokens {
            calls: AtomicUsize::new(0),
        },
        tx,
    ));
    match next_event(&mut rx).await {
        ChannelEvent::Disconnected { reason, retry_in } => {
            assert!(reason.contains("Invalid JWT"), "{reason}");
            assert_eq!(retry_in, Duration::from_secs(1));
        }
        other => panic!("expected disconnect, got {other:?}"),
    }
    drop(rx);
    let _ = tokio::time::timeout(Duration::from_secs(3), client).await;
    server.abort();
}
