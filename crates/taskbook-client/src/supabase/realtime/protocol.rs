//! Phoenix channels wire format as spoken by Supabase Realtime, serializer
//! vsn 2.0.0 (realtime-js's default `DEFAULT_VSN`).
//!
//! Text frames are a 5-element JSON array, per realtime-js
//! `lib/serializer.ts` `encode`/`decode`:
//!
//! ```text
//! [join_ref, ref, topic, event, payload]
//! ```
//!
//! Frames used here, as realtime-js builds them:
//!
//! - heartbeat (RealtimeClient `sendHeartbeat`):
//!   `[null, "<ref>", "phoenix", "heartbeat", {}]`
//! - join (RealtimeChannel `subscribe` -> `updateJoinPayload({config, access_token})`):
//!   `["<jr>", "<jr>", "realtime:<name>", "phx_join",
//!     {"config": {"broadcast": {"ack": false, "self": false},
//!                 "presence": {"key": "", "enabled": false},
//!                 "postgres_changes": [{"event", "schema", "table", "filter"?}],
//!                 "private": false},
//!      "access_token": "<jwt>"}]`
//! - token rotation (RealtimeClient `_performAuth`):
//!   `["<jr>", "<ref>", "realtime:<name>", "access_token", {"access_token": "<jwt>"}]`
//! - reply: `[jr, ref, topic, "phx_reply", {"status": "ok"|"error", "response": {..}}]`;
//!   a join reply's response carries `postgres_changes: [{id, event, schema, table, filter}]`
//!   in binding order.
//! - change (consumed in RealtimeChannel `_updateFilterTransform`):
//!   `[jr, null, topic, "postgres_changes",
//!     {"ids": [<binding id>..], "data": {"schema", "table", "commit_timestamp",
//!      "type": "INSERT"|"UPDATE"|"DELETE", "columns", "record", "old_record", "errors"}}]`
//!
//! vsn 2.0.0 also defines binary frames for user broadcast (kinds 3/4). They
//! are only sent for `broadcast` subscriptions, which this client does not
//! join yet; [`decode`] rejects binary input and the client drops it.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const VSN: &str = "2.0.0";
pub const PHOENIX_TOPIC: &str = "phoenix";

pub mod event {
    pub const JOIN: &str = "phx_join";
    pub const REPLY: &str = "phx_reply";
    pub const ERROR: &str = "phx_error";
    pub const CLOSE: &str = "phx_close";
    pub const LEAVE: &str = "phx_leave";
    pub const HEARTBEAT: &str = "heartbeat";
    pub const ACCESS_TOKEN: &str = "access_token";
    pub const POSTGRES_CHANGES: &str = "postgres_changes";
    pub const SYSTEM: &str = "system";
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub join_ref: Option<String>,
    pub r#ref: Option<String>,
    pub topic: String,
    pub event: String,
    pub payload: Value,
}

impl Message {
    pub fn encode(&self) -> String {
        json!([
            self.join_ref,
            self.r#ref,
            self.topic,
            self.event,
            self.payload
        ])
        .to_string()
    }
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum DecodeError {
    #[error("invalid JSON frame: {0}")]
    Json(String),
    #[error("frame is not a 5-element [join_ref, ref, topic, event, payload] array")]
    Shape,
}

pub fn decode(text: &str) -> Result<Message, DecodeError> {
    let v: Value = serde_json::from_str(text).map_err(|e| DecodeError::Json(e.to_string()))?;
    let Value::Array(mut parts) = v else {
        return Err(DecodeError::Shape);
    };
    if parts.len() != 5 {
        return Err(DecodeError::Shape);
    }
    let payload = parts.pop().expect("len 5");
    let opt_str = |v: &Value| -> Result<Option<String>, DecodeError> {
        match v {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.clone())),
            _ => Err(DecodeError::Shape),
        }
    };
    let req_str = |v: &Value| v.as_str().map(str::to_string).ok_or(DecodeError::Shape);
    Ok(Message {
        join_ref: opt_str(&parts[0])?,
        r#ref: opt_str(&parts[1])?,
        topic: req_str(&parts[2])?,
        event: req_str(&parts[3])?,
        payload,
    })
}

pub fn heartbeat(r#ref: String) -> Message {
    Message {
        join_ref: None,
        r#ref: Some(r#ref),
        topic: PHOENIX_TOPIC.into(),
        event: event::HEARTBEAT.into(),
        payload: json!({}),
    }
}

/// One `postgres_changes` binding. `filter` is a PostgREST-style
/// `column=op.value` expression; Realtime cannot filter DELETE events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostgresChangesFilter {
    pub event: String,
    pub schema: String,
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
}

pub fn join(
    topic: &str,
    join_ref: String,
    bindings: &[PostgresChangesFilter],
    access_token: &str,
) -> Message {
    Message {
        join_ref: Some(join_ref.clone()),
        r#ref: Some(join_ref),
        topic: topic.into(),
        event: event::JOIN.into(),
        payload: json!({
            "config": {
                "broadcast": { "ack": false, "self": false },
                "presence": { "key": "", "enabled": false },
                "postgres_changes": bindings,
                "private": false,
            },
            "access_token": access_token,
        }),
    }
}

pub fn access_token(topic: &str, join_ref: String, r#ref: String, token: &str) -> Message {
    Message {
        join_ref: Some(join_ref),
        r#ref: Some(r#ref),
        topic: topic.into(),
        event: event::ACCESS_TOKEN.into(),
        payload: json!({ "access_token": token }),
    }
}

pub fn leave(topic: &str, join_ref: String, r#ref: String) -> Message {
    Message {
        join_ref: Some(join_ref),
        r#ref: Some(r#ref),
        topic: topic.into(),
        event: event::LEAVE.into(),
        payload: json!({}),
    }
}

/// `phx_reply` payload.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Ok(Value),
    Error(Value),
}

pub fn parse_reply(payload: &Value) -> Option<Reply> {
    let response = payload.get("response").cloned().unwrap_or(Value::Null);
    match payload.get("status")?.as_str()? {
        "ok" => Some(Reply::Ok(response)),
        _ => Some(Reply::Error(response)),
    }
}

/// Server-assigned binding as echoed in a join reply.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerBinding {
    pub id: Value,
    pub event: String,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub table: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
}

/// Match the join reply's `postgres_changes` to the requested bindings by
/// position, as realtime-js `_updatePostgresBindings` does, returning the
/// server ids. A mismatch means the server subscribed to something else.
pub fn match_bindings(
    requested: &[PostgresChangesFilter],
    response: &Value,
) -> Result<Vec<Value>, String> {
    let server: Vec<ServerBinding> = match response.get("postgres_changes") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| e.to_string())?,
        None if requested.is_empty() => return Ok(vec![]),
        None => return Err("join reply has no postgres_changes".into()),
    };
    if server.len() != requested.len() {
        return Err(format!(
            "server returned {} postgres_changes bindings, requested {}",
            server.len(),
            requested.len()
        ));
    }
    let empty = |s: &Option<String>| s.as_deref().filter(|v| !v.is_empty()).map(str::to_string);
    requested
        .iter()
        .zip(server)
        .map(|(req, srv)| {
            let same = srv.event == req.event
                && empty(&srv.schema) == empty(&Some(req.schema.clone()))
                && empty(&srv.table) == empty(&Some(req.table.clone()))
                && empty(&srv.filter) == empty(&req.filter);
            if same {
                Ok(srv.id)
            } else {
                Err("mismatch between server and client bindings for postgres changes".into())
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ChangeType {
    Insert,
    Update,
    Delete,
}

/// `postgres_changes` payload.
#[derive(Debug, Clone, Deserialize)]
pub struct PostgresChange {
    /// Server binding ids this change matched. One consumer per channel
    /// here, so not used for dispatch yet (needed once a channel carries
    /// bindings for several consumers).
    #[serde(default)]
    #[allow(dead_code)]
    pub ids: Vec<Value>,
    pub data: ChangeData,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChangeData {
    #[serde(rename = "type")]
    pub kind: ChangeType,
    pub schema: String,
    pub table: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub commit_timestamp: Option<String>,
    /// New row (INSERT/UPDATE). Columns are raw WAL JSON values.
    #[serde(default)]
    pub record: Option<serde_json::Map<String, Value>>,
    /// Old row (UPDATE/DELETE). Primary key only unless REPLICA IDENTITY FULL,
    /// and primary key only on DELETE under RLS regardless.
    #[serde(default)]
    pub old_record: Option<serde_json::Map<String, Value>>,
    /// Set when the row exceeded the 1 MB change payload limit; Realtime then
    /// drops every column whose value is larger than 64 bytes. Truncation is
    /// detected from the missing columns themselves, so this is informational.
    #[serde(default)]
    #[allow(dead_code)]
    pub errors: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_frame_matches_realtime_js() {
        assert_eq!(
            heartbeat("7".into()).encode(),
            r#"[null,"7","phoenix","heartbeat",{}]"#
        );
    }

    #[test]
    fn join_frame_matches_realtime_js() {
        let b = vec![
            PostgresChangesFilter {
                event: "INSERT".into(),
                schema: "public".into(),
                table: "items".into(),
                filter: Some("user_id=eq.u1".into()),
            },
            PostgresChangesFilter {
                event: "DELETE".into(),
                schema: "public".into(),
                table: "items".into(),
                filter: None,
            },
        ];
        let msg = join("realtime:t", "1".into(), &b, "jwt");
        let v: Value = serde_json::from_str(&msg.encode()).unwrap();
        assert_eq!(
            v,
            json!(["1", "1", "realtime:t", "phx_join", {
                "config": {
                    "broadcast": {"ack": false, "self": false},
                    "presence": {"key": "", "enabled": false},
                    "postgres_changes": [
                        {"event": "INSERT", "schema": "public", "table": "items", "filter": "user_id=eq.u1"},
                        {"event": "DELETE", "schema": "public", "table": "items"}
                    ],
                    "private": false
                },
                "access_token": "jwt"
            }])
        );
    }

    #[test]
    fn access_token_frame() {
        assert_eq!(
            access_token("realtime:t", "1".into(), "9".into(), "jwt2").encode(),
            r#"["1","9","realtime:t","access_token",{"access_token":"jwt2"}]"#
        );
    }

    #[test]
    fn decode_round_trips_and_rejects_garbage() {
        let m = decode(r#"["1",null,"realtime:t","postgres_changes",{"ids":[1]}]"#).unwrap();
        assert_eq!(m.join_ref.as_deref(), Some("1"));
        assert_eq!(m.r#ref, None);
        assert_eq!(m.event, "postgres_changes");
        assert_eq!(decode(&m.encode()).unwrap(), m);

        assert_eq!(decode(r#"{"topic":"x"}"#), Err(DecodeError::Shape));
        assert_eq!(decode(r#"[null,null,"t","e"]"#), Err(DecodeError::Shape));
        assert_eq!(decode(r#"[1,null,"t","e",{}]"#), Err(DecodeError::Shape));
        assert!(matches!(decode("nope"), Err(DecodeError::Json(_))));
    }

    #[test]
    fn join_reply_bindings_matched_by_position() {
        let req = vec![PostgresChangesFilter {
            event: "UPDATE".into(),
            schema: "public".into(),
            table: "items".into(),
            filter: Some("user_id=eq.u".into()),
        }];
        let ok = json!({"postgres_changes": [
            {"id": 30636876, "event": "UPDATE", "schema": "public", "table": "items", "filter": "user_id=eq.u"}
        ]});
        assert_eq!(match_bindings(&req, &ok).unwrap(), vec![json!(30636876)]);

        let wrong = json!({"postgres_changes": [
            {"id": 1, "event": "UPDATE", "schema": "public", "table": "other", "filter": "user_id=eq.u"}
        ]});
        assert!(match_bindings(&req, &wrong).is_err());
        assert!(match_bindings(&req, &json!({})).is_err());
    }

    #[test]
    fn parses_postgres_change_payloads() {
        let insert = json!({"ids": [30636876], "data": {
            "schema": "public", "table": "items", "commit_timestamp": "2026-12-05T10:00:00.000Z",
            "type": "INSERT", "columns": [{"name": "id", "type": "uuid"}],
            "record": {"id": "r1", "item_key": "3", "archived": false, "data": "ZA==", "nonce": "bg=="},
            "old_record": null, "errors": null
        }});
        let c: PostgresChange = serde_json::from_value(insert).unwrap();
        assert_eq!(c.data.kind, ChangeType::Insert);
        assert_eq!(c.data.record.unwrap()["item_key"], "3");

        let delete = json!({"ids": [1], "data": {
            "schema": "public", "table": "items", "type": "DELETE",
            "old_record": {"id": "r1"}, "errors": null
        }});
        let c: PostgresChange = serde_json::from_value(delete).unwrap();
        assert_eq!(c.data.kind, ChangeType::Delete);
        assert_eq!(c.data.old_record.unwrap()["id"], "r1");
    }

    #[test]
    fn parses_replies() {
        assert_eq!(
            parse_reply(&json!({"status": "ok", "response": {}})),
            Some(Reply::Ok(json!({})))
        );
        assert_eq!(
            parse_reply(&json!({"status": "error", "response": {"reason": "unmatched topic"}})),
            Some(Reply::Error(json!({"reason": "unmatched topic"})))
        );
    }
}
