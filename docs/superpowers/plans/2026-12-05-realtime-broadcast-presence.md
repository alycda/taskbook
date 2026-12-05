# Realtime Broadcast + Presence (Device/Agent Status, Shared Boards) — Handoff & Plan

> **For agentic workers:** Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan phase by phase. Steps use checkbox (`- [ ]`) syntax. Phases 0 and 1 are implementation-ready. Phase 2 is blocked on the decisions in [Open decisions](#open-decisions); do not start it until they are answered.

**Goal:** Build on the Supabase Realtime client (commit `2a89abe`) in three steps: Broadcast and Presence protocol support (Phase 0), live device/agent status for one user (Phase 1), and boards shared between users (Phase 2).

**Architecture:** The hand-written Phoenix channels client in `crates/taskbook-client/src/supabase/realtime/` grows into a multi-channel socket with an outbound push path. Presence and Broadcast ride on **private** channels authorized by RLS on `realtime.messages`. Payloads are encrypted client-side like items, so Supabase sees topic names and timing only. For shared boards, the hard part is key distribution, not transport.

**Tech Stack:** Rust, tokio + tokio-tungstenite (already present), serde_json. Phase 2 likely adds an X25519/HPKE crate (see decisions).

**Reference:** `docs/supabase.md` (current backend), realtime-js sources in `supabase/supabase-js` → `packages/core/realtime-js/src/` (`RealtimeChannel.ts`, `RealtimeClient.ts`, `lib/serializer.ts`, `RealtimePresence.ts`), Supabase docs: `guides/realtime/{broadcast,presence,authorization}`.

---

## Handoff: where things stand

### What exists (commit `2a89abe`)

| Piece | File | Notes |
|---|---|---|
| Phoenix frames, vsn 2.0.0 JSON | `supabase/realtime/protocol.rs` | heartbeat, join, access_token, leave, reply parsing, `postgres_changes` payloads. **No binary frames.** |
| Socket loop | `supabase/realtime/client.rs` | **One channel per socket**, inbound only (no push API besides join/heartbeat/access_token/leave). Join timeout, heartbeat timeout, realtime-js backoff, token rotation. |
| Taskbook consumer | `supabase/realtime/mod.rs` | `postgres_changes` → decrypted `RemoteChange`. `id → (archived, key)` index for DELETEs. |
| TUI glue | `tui/event.rs`, `tui/app.rs::apply_remote_change` | `Event::Remote(RemoteChange)`. |
| Session | `supabase/session.rs` | File-locked refresh. Realtime gets tokens via `TokenSource`. |
| Tests | `realtime/tests.rs` (mock Phoenix server over a real socket), `supabase/e2e_tests.rs` (`#[ignore]`, live stack) | |

### Verified against a real stack (this session)

These were checked on Realtime v2.34.47, GoTrue v2.177.0 and PostgREST v12.2.12:

- The join frame and `postgres_changes` bindings (positional id match) are accepted.
- DELETE events from another user never reach the consumer.
- The server enforces JWT expiry on live channels to the second. A channel with a frozen token got `system` `{"status":"error","message":"Token has expired 0 seconds ago"}` at t=TTL. The `access_token` push keeps it alive (226s soak on 90s tokens).
- Reproduction recipe: [Appendix A](#appendix-a-local-e2e-stack).

### Protocol facts for this plan: verified vs. still to check

Verified by reading realtime-js source this session:

- **Push shape:** `channel.send({type, event, payload})` pushes **Phoenix event = `type`** with **payload = the whole args object**:
  - `[jr, ref, topic, "broadcast", {"type":"broadcast","event":E,"payload":P}]`
  - `[jr, ref, topic, "presence", {"type":"presence","event":"track","payload":P}]`
  - `[jr, ref, topic, "presence", {"type":"presence","event":"untrack"}]`
- **Join config:** `{"broadcast":{"ack":bool,"self":bool,"replay"?},"presence":{"key":str,"enabled":bool},"postgres_changes":[..],"private":bool}`. `presence.enabled` is true if there is a presence listener **or** `config.presence.enabled`. It gates *receiving* presence. `track()` always publishes.
- **vsn 2.0.0 binary frames** (`lib/serializer.ts`). Lengths are u8 byte counts of the UTF-8 encoding, max 255 each:
  - **client → server, kind 3 `userBroadcastPush`:** `[3, len(join_ref), len(ref), len(topic), len(event), len(meta), encoding]` then `join_ref, ref, topic, event, meta, payload`. `encoding` is 0 for raw binary or 1 for JSON. `meta` is JSON of the allow-listed keys (default `["persist"]`), or empty. realtime-js uses this for **every** broadcast push whose `payload.event` is a string.
  - **server → client, kind 4 `userBroadcast`:** `[4, len(topic), len(event), len(meta), encoding]` then `topic, event, meta, payload`. It decodes to `{join_ref:null, ref:null, topic, event:"broadcast", payload:{type:"broadcast", event, payload, meta?}}`.
  - Since this client already connects with `vsn=2.0.0`, **the server may send kind-4 binary frames as soon as a broadcast binding exists.** `client.rs` currently drops binary frames, so the decoder must ship before any broadcast subscription.
- **Timeouts:** push timeout `DEFAULT_TIMEOUT = 10000` ms. `MAX_PUSH_BUFFER_SIZE = 100`.
- **REST fallback:** `POST {url}/realtime/v1/api/broadcast` `{messages:[{topic, event, payload, private}]}`. realtime-js says `httpSend` needs Realtime ≥ v2.97.0.

Verified in Supabase docs:

- Private-channel authorization is RLS on `realtime.messages`. `realtime.topic()` returns the topic being joined. `realtime.messages.extension` is `'broadcast'` or `'presence'`. `select` gates receive, `insert` gates send/track.
- RLS is already enabled on `realtime.messages`. **Do not** `alter table ... enable row level security` in a migration: it fails with `42501 must be owner` and aborts the rest of the migration.
- Enforcing private channels requires turning **off** "Allow public access" in project Realtime settings.
- Broadcast from the database: `realtime.broadcast_changes(topic, event, op, table, schema, NEW, OLD)` and `realtime.send(payload, event, topic, private)`. Messages persist 3 days. Replay works only on private channels and only for DB-originated messages. A daily `realtime.messages` partition is created only when a client connects; until then `realtime.send` logs `WarnSendingBroadcastMessage`.
- Presence notifies all subscribers on every change. Don't `track()` at high frequency.

**Not yet verified, check before relying on it (Task 0.0):**

1. The `presence_state` / `presence_diff` frame shapes. realtime-js delegates to `@supabase/phoenix`, which was not read. Expected (standard Phoenix Presence): `presence_state` = `{key: {metas: [{phx_ref, ...payload}]}}`, `presence_diff` = `{joins: {...}, leaves: {...}}` with the same shape.
2. Whether `realtime.topic()` returns the topic **with or without** the `realtime:` prefix. realtime-js joins `realtime:<name>` and REST-broadcasts `subTopic` = `<name>`. Docs examples compare against bare names (`'room-1'`), so probably without.
3. The join-reply error for an unauthorized private join, so the client can surface it distinctly from transient failures. Expected: `phx_reply` `status:"error"` with an "Unauthorized" reason.
4. Minimum Realtime version for `broadcast_changes` and replay. The e2e harness pins v2.34.47; bump it (Appendix A) if needed.

---

## Phase 0 — Protocol groundwork (no user-visible change)

Exit criterion: the existing `postgres_changes` feed works unchanged on the refactored socket, and Broadcast and Presence can be sent and received in tests (mock server plus live stack).

### Task 0.0: Verify the open protocol facts

- [ ] Extend the e2e harness with a throwaway test (do not commit it, like the negative control in this session). It joins a channel with `presence.enabled=true` from two sockets, `track`s from one, and dumps raw frames. Record the actual `presence_state`/`presence_diff` JSON as fixtures in `realtime/tests/fixtures/` and add them to this doc.
- [ ] Same harness: a public broadcast round trip with `self:true`. Confirm kind-4 binary arrives, and that a kind-3 push is accepted.
- [ ] Private channel: add a `realtime.messages` policy comparing `realtime.topic()` against both `'x'` and `'realtime:x'`, and record which one matches.

### Task 0.1: Binary codec

**Files:** `supabase/realtime/protocol.rs`

- [ ] Add `encode_user_broadcast_push(join_ref, ref, topic, event, meta: Option<&Value>, payload: BroadcastPayload) -> Result<Vec<u8>, EncodeError>`. `BroadcastPayload` is `Json(Value)` or `Binary(Vec<u8>)`. Reject any field over 255 bytes, as realtime-js does.
- [ ] Add `decode_binary(&[u8]) -> Result<Message, DecodeError>` for kind 4. Produce the same `Message` realtime-js produces: `event:"broadcast"`, `payload:{type, event, payload, meta?}`. Raw-binary payloads (`encoding == 0`) need a `Value`-free representation: carry them as `InboundPayload::Binary(Vec<u8>)` on a separate enum rather than base64-in-JSON.
- [ ] Tests: byte-exact fixtures built by hand from the layout above, including multi-byte UTF-8 in topic and event (realtime-js fixed a length bug there), plus 255/256-byte boundaries.

### Task 0.2: Multi-channel socket + outbound pushes

**Files:** `supabase/realtime/client.rs` (substantial refactor), `realtime/mod.rs`

Today `connect_once` owns one topic. Shared boards need one channel per board, and Supabase limits concurrent connections per project, so one socket per channel does not scale. Refactor the socket to own many channels.

- [ ] Add a `Socket` task that owns the websocket, heartbeat and backoff. It holds `HashMap<topic, ChannelState{join_ref, config, joined, pending_pushes}>`.
- [ ] Callers get a `ChannelHandle` with `push(event, payload) -> oneshot<Reply|Timeout>`, `track(payload)`, `untrack()`, `broadcast(event, payload)` and `leave()`. Commands reach the socket task through `mpsc<Command>`. Replies are matched by `ref` with a 10s timeout.
- [ ] Buffer pushes until joined, capped at 100 (`MAX_PUSH_BUFFER_SIZE`). When full, drop the oldest **broadcast** push but never a `track`.
- [ ] On reconnect, rejoin every channel. **Re-send the last `track` payload after each rejoin.** Server-side presence is tied to the socket process, so it is gone after a reconnect.
- [ ] Per-channel `join_ref` membership check (`isMember`), already done for one channel.
- [ ] Rotate `access_token` on every joined channel.
- [ ] Dispatch inbound frames per channel: `postgres_changes` (by `ids`), `broadcast` (by `payload.event`), `presence_state`, `presence_diff`, `system`, `phx_error`, `phx_close`. A channel-level error rejoins **that channel** with realtime-js rejoin backoff (`[1s, 2s, 5s]` then 10s) instead of reconnecting the socket. A socket-level failure still reconnects everything.
- [ ] Keep `RemoteChange` and the `subscribe()` signature for the items feed. Port `realtime/mod.rs` onto a `ChannelHandle`.
- [ ] Tests: port the existing mock-server tests. Add two channels on one socket, push/reply matching, push timeout, buffer-until-joined, re-track-after-reconnect, and a channel error that rejoins one channel without dropping the other.

### Task 0.3: Presence state machine

**Files:** new `supabase/realtime/presence.rs`

- [ ] Port Phoenix `Presence.syncState` / `syncDiff` semantics. State is `HashMap<key, Vec<Meta>>` with `phx_ref` identity. Emit `Join{key, new_metas}` and `Leave{key, left_metas}` events plus the merged state. Note that `presence_diff` can arrive before `presence_state` after a join; Phoenix buffers diffs until the first state arrives, so do the same.
- [ ] Unit tests use the fixtures recorded in Task 0.0.

---

## Phase 1 — Live device / agent status (single user)

The feature: the TUI shows which of your devices and agents are online and what they are working on. For example, "laptop (tui) · desktop (tui) · claude (mcp) — working on #12". An MCP agent's focus shows as a marker on the item row.

### Design

- **Topic:** `realtime:tb:user:<auth.uid()>`, private. One per user. Phase 2 board channels are separate.
- **Presence key:** a stable device id, a uuid persisted in `~/.taskbook/device.json` (not in credentials, which logout deletes). The MCP server uses `<device id>:mcp` so the agent and the human TUI on the same machine are distinct entries.
- **Presence payload (encrypted):** `{"e": base64(ciphertext), "n": base64(nonce)}` over `{"name", "kind": "tui"|"mcp"|"cli", "version", "focus": {"item_key"?, "archived"?}, "activity": "idle"|"editing"|"agent", "since"}`, using the same AES-GCM key as items. Supabase sees that *a* device is online, not what it is doing. Undecryptable metas (another key) show as "unknown device".
- **Who tracks:**
  - The TUI tracks while open.
  - `tb --mcp` tracks for the life of the stdio session.
  - One-shot CLI commands never join presence (too short-lived, and it would churn joins and leaves).
  - `tb --status` joins briefly, waits for `presence_state` (2s timeout), lists devices, and leaves.
- **Update policy:** `track()` only when focus or activity changes, debounced to at most once per second. Never on cursor movement (see the docs caution).
- **Broadcast on this channel (optional):** an ephemeral "refresh hint" when a device finishes a bulk operation. This is not needed while `postgres_changes` carries data, so skip it unless a use appears.

### Task 1.1: Schema — `realtime.messages` policies

**Files:** new `supabase/migrations/<ts>_taskbook_user_channel.sql`

- [ ] `select` and `insert` policies on `realtime.messages` for `authenticated` where `realtime.messages.extension in ('presence','broadcast')` and `(select realtime.topic()) = 'tb:user:' || (select auth.uid())::text`. Use the prefix form decided in Task 0.0.
- [ ] No `enable row level security` statement (see Handoff).
- [ ] Document in `docs/supabase.md`: turn off "Allow public access" in Realtime settings.
- [ ] e2e: a second user joining `tb:user:<A>` gets the unauthorized join error. User A on two devices sees both presence entries.

### Task 1.2: Device identity + payload codec

**Files:** new `supabase/presence_payload.rs`, `directory.rs` or `credentials.rs` sibling for `device.json`

- [ ] `DeviceId::load_or_create()` creates the file with 0600 permissions using an atomic write (same pattern as `Credentials::save`).
- [ ] `DeviceStatus` struct, plus `encrypt`/`decrypt` to and from the `{e, n}` envelope. Tests: round trip, and a wrong key yields `None`, not an error.

### Task 1.3: TUI integration

**Files:** `tui/event.rs`, `tui/app.rs`, `tui/ui.rs` (status line), `tui/widgets/*` (item marker)

- [ ] `Event::Presence(PresenceView)` carries the decrypted, merged per-device list, excluding self.
- [ ] Track on startup. Update focus when the selected item changes (debounced) and set `activity:"editing"` while an edit popup is open.
- [ ] Status line: device count plus agent activity. Item row: a marker when any `kind:"mcp"` device has that item in focus.
- [ ] Untrack and leave on quit. A crash is covered by the server dropping presence with the socket.

### Task 1.4: MCP integration

**Files:** `mcp/mod.rs`, `mcp/tools.rs`

- [ ] `tb --mcp` starts a presence-only realtime thread when the Supabase backend is active. Focus is updated by tools that target one item (`set_task_state` → `in_progress` sets focus and `activity:"agent"`; `edit_item` sets focus).
- [ ] New read-only tool `list_devices` returns the decrypted presence list, so an agent can see that the human is editing #12 and avoid clobbering it.
- [ ] Stdout is the JSON-RPC channel: the realtime thread must never print.

### Task 1.5: `tb --status` presence listing + docs

- [ ] Brief join, `presence_state`, print, leave, as described above.
- [ ] `docs/supabase.md`: a Presence section covering what is encrypted and what Supabase can observe (topic name, which includes the user id; join/leave timing; payload sizes).

---

## Phase 2 — Shared boards (blocked on decisions)

### Why this is mostly not a transport problem

1. **Boards are not entities today.** A board is a string label on an item (`boards: Vec<String>`), and an item can be on several boards. A shared board must be an entity with an id, members and a key. An item on a shared board then belongs to exactly that board. That changes the data model, not just storage.
2. **Item ids collide across writers.** Ids are allocated locally as `max + 1`. With several users that collides routinely, not just in rare races. Shared-board items need globally unique keys (UUIDv7/ULID) with locally mapped display numbers.
3. **Key distribution.** All data is encrypted with one per-user key that never leaves the device. A shared board needs a per-board content key (BK) that every member holds, and revoking a member means rotating BK and re-encrypting the board's items.

### Proposed design (recommendation, pending decisions)

- **Keys:** each user generates an X25519 keypair. The public key goes in `public.profiles(user_id, public_key, fingerprint)`. The private key is stored next to the encryption key, encrypted at rest with it. The board owner generates BK and wraps it to each member (HPKE base mode, or libsodium-style sealed box) in `board_members.wrapped_key`. Item ciphertext uses BK with the existing AES-GCM scheme.
  - **Threat:** Supabase could substitute a public key (MITM at share time). Mitigate with `tb --share` showing both fingerprints for out-of-band comparison, and pin fingerprints locally after the first verification (TOFU with an explicit verify step).
  - **Simpler alternative** (decision D2): share BK out of band as a passphrase or encoded key. No PKI, worse UX, same revocation cost.
- **Schema:** `boards(id uuid pk, owner uuid, created_at)`, `board_members(board_id, user_id, role, wrapped_key, key_version)`, `board_items(id uuid pk, board_id, item_uid, data, nonce, key_version, updated_at, updated_by)`. Keep personal `items` as is; don't overload it with a nullable `board_id`. RLS: membership via a `security definer` helper `is_board_member(board_id)` to avoid recursive RLS on `board_members`.
- **Realtime transport for board data: Broadcast from the database, not `postgres_changes`.** A trigger on `board_items` calls `realtime.broadcast_changes('tb:board:' || board_id, TG_OP, TG_OP, TG_TABLE_NAME, TG_TABLE_SCHEMA, NEW, OLD)`. Members join private channel `realtime:tb:board:<id>`, authorized by a `realtime.messages` select policy using `is_board_member`. Why:
  - `postgres_changes` runs a per-subscriber RLS check on every change, and membership subqueries make that check expensive.
  - Trigger-side `OLD` is the full row, so DELETEs no longer need the id-index workaround or leak primary keys to non-members.
  - Replay (private channels, DB-originated messages, 3-day retention) can cover reconnect gaps instead of a full reload. Verify the replay semantics in Task 0.0.
  - Consider migrating personal `items` to the same mechanism later (`tb:user:<id>` topic), which would remove the DELETE caveat from `docs/supabase.md`.
- **Ephemeral collaboration signals** (for example "Alice is editing #12") use client broadcast on the board channel with `self:false`, encrypted with BK. Presence on the board channel shows members online, encrypted the same way as Phase 1.
- **Concurrency:** with more writers, per-item last-writer-wins becomes visible. Add optimistic concurrency: PostgREST `PATCH ... ?id=eq.X&updated_at=eq.<seen>`, retry or surface a conflict when 0 rows are returned. Recommended for `board_items` from the start.

### Phase 2 tasks (to be detailed after decisions)

- [ ] 2.1 Keypair generation and storage, `profiles` table, fingerprint display (`tb --whoami`).
- [ ] 2.2 Schema: boards, board_members, board_items, `is_board_member`, RLS, broadcast trigger, `realtime.messages` policies.
- [ ] 2.3 `tb --share-board <name> --with <email>`, `--unshare` (with BK rotation and re-encryption), `--accept`.
- [ ] 2.4 Item model: a shared-board item variant with `item_uid` and a local display-id map. Render in board view with a shared marker.
- [ ] 2.5 Board channel subscription: `broadcast_changes` payload → `RemoteChange` (one decrypt per event; no index needed).
- [ ] 2.6 Optimistic concurrency on `board_items` updates, and conflict UX in the TUI.
- [ ] 2.7 e2e: two users, share, concurrent edits, revoke (the revoked member cannot decrypt new items and cannot join the channel).

---

## Open decisions

| # | Question | Recommendation | Why it matters |
|---|---|---|---|
| D1 | Encrypt presence payloads? | **Yes** (Phase 1 design) | Otherwise Supabase sees device names and what you are working on. The cost is that undecryptable entries show as "unknown". |
| D2 | Shared-board key distribution: X25519 + wrapped BK, or an out-of-band shared key? | **X25519 + HPKE** with fingerprint verification | Determines new crypto dependencies, the `profiles` table, and the share UX. |
| D3 | Shared board = new entity with single-board items, or keep multi-board labels? | **New entity**; items on a shared board belong to it only | Multi-board labels across different encryption keys have no coherent semantics. |
| D4 | Shared-board transport: Broadcast from DB, or `postgres_changes`? | **Broadcast from DB** | Scaling, DELETE semantics, and replay. Requires a newer Realtime. |
| D5 | Migrate personal items to Broadcast from DB as well? | Later, after Phase 2 proves it | Removes the DELETE caveat, but needs a migration and keeping both paths during rollout. |
| D6 | Is Supabase the only backend for these features, or does tb-server need parity? | Supabase-only, documented | tb-server would need its own websocket/presence server, which is a much larger scope. |

---

## Appendix A: local e2e stack

This is how the stack was rebuilt in a sandbox without Docker Hub quota or IPv6. On a normal machine, `supabase start` is simpler. Its gateway is `http://127.0.0.1:54321`, so the nginx step is not needed there.

- **Images:** `public.ecr.aws/supabase/postgres:15.8.1.085`, `supabase/gotrue:v2.177.0`, `supabase/realtime:v2.34.47`. Use the PostgREST static binary from GitHub releases (`postgrest-v12.2.12-linux-static-x86-64.tar.xz`). Docker Hub rate-limited some pulls; ECR mirrors most Supabase images.
- **Postgres:** run with `--network host`, `POSTGRES_PASSWORD`, `JWT_SECRET`, and `postgres -c config_file=/etc/postgresql/postgresql.conf`. Then:
  - `alter user authenticator with password '<pw>'`
  - `alter user supabase_auth_admin with password '<pw>'`
  - `create schema _realtime`
  - apply `supabase/migrations/*.sql` after GoTrue has created `auth.users`
- **GoTrue:** `GOTRUE_MAILER_AUTOCONFIRM=true`. Set `GOTRUE_JWT_EXP=90` for token-rotation soaks.
- **Realtime:** `SEED_SELF_HOST=true`, `API_JWT_SECRET=<jwt secret>`, `DB_*`, `DB_IP_VERSION=ipv4`, `DNS_NODES=''`, `ERL_AFLAGS=-proto_dist inet_tcp`. On a kernel without IPv6, the HTTP listener's hardcoded `socket_opts: [:inet6]` in `/app/releases/<v>/runtime.exs` must be patched to `[:inet]` and mounted read-only. This affects only the listener socket option, not the protocol.
- **Gateway (nginx):**
  - `/auth/v1/` → `:9999/`
  - `/rest/v1/` → `:3000/`
  - `/realtime/v1/` → `:4000/socket/` with websocket upgrade headers and `Host: realtime-dev.localhost`. Realtime resolves the tenant from the first Host label.
- **Anon key:** an HS256 JWT `{role: "anon", iss: "supabase"}` signed with the JWT secret.
- **Run:** prepare three homes with `tb --register` / `--login`, then `cargo test -p taskbook-client e2e_realtime -- --ignored --nocapture` with the env vars listed in `supabase/e2e_tests.rs`. Set `TB_E2E_SOAK_SECS` for the token-expiry soak.
- **For Phase 0+, bump Realtime** to a version that supports `broadcast_changes`, replay and the REST broadcast endpoint (≥ v2.97.0 per realtime-js), and re-check the IPv6 patch location.
