# Supabase Backend

As an alternative to running `tb-server`, `tb` can sync through a Supabase
project: Supabase Auth for accounts, PostgREST for storage, and Realtime
`postgres_changes` for live updates. Encryption is the same as with
`tb-server`: AES-256-GCM on the client, with a key that never leaves the
device. Supabase stores ciphertext only.

## Setup

1. Apply the schema in [`supabase/migrations/`](../supabase/migrations/) to
   your project (`supabase db push`, or paste it into the SQL editor). It
   creates `public.items` with row level security and adds the table to the
   `supabase_realtime` publication.
2. Register, or log in on another device:

```bash
tb --register --supabase-url https://<ref>.supabase.co --anon-key <anon key> --email you@example.com
tb --login    --supabase-url https://<ref>.supabase.co --anon-key <anon key> --email you@example.com --key <encryption key>
```

The anon key is public. Access control is enforced by RLS, not by the key.
Supabase Auth signs in with email, so `--username` is only stored as user
metadata.

If the project requires email confirmation, `--register` prints the
encryption key and asks you to confirm before running `--login`. **Save the
key either way.** It cannot be recovered.

3. Optionally push existing local data with `tb --migrate`. This has
   replace-all semantics: rows that exist in the project but not locally are
   deleted.

The resulting config:

```json
"sync": {
  "enabled": true,
  "backend": "supabase",
  "url": "https://<ref>.supabase.co",
  "anonKey": "<anon key>"
}
```

`backend` selects the variant: `"server"` (the default, and what a config
without `backend` means) or `"supabase"`. The project settings are required
for `"supabase"`. A config missing them fails to load instead of failing on
first sync. `tb --logout` sets `enabled` to `false` and keeps the rest, so a
later `--login` or `--migrate` reuses the project.

`tb --status`, `tb --logout` (revokes this device's refresh token) and the
MCP server all work with this backend.

## How it works

### Storage: per-row diffs, not whole-set replace

`StorageBackend::set` is whole-set by contract. `SupabaseStorage` remembers
the plaintext it last read or wrote for each partition (active/archived) and
sends only the difference:

- an upsert (`on_conflict=user_id,archived,item_key`) for each new or changed item
- a `DELETE ... item_key=in.(...)` for removed items

Checking one task out of 2,500 therefore writes one row and produces one
Realtime event. A side effect is that concurrent writers conflict per item
rather than per set. Edits to items you didn't touch survive your write.
Edits to the same item are still last-writer-wins.

Reads page with `limit`/`offset` because hosted Supabase caps responses at
1000 rows (`db-max-rows`).

### Realtime: one decrypted row per event

The TUI subscribes to `postgres_changes` on `items` over a Phoenix channels
websocket that `tb` drives itself (tokio + tokio-tungstenite; there is no
official Rust Realtime client). Each event carries the changed row, so the
TUI decrypts and applies that one item without refetching anything. On every
(re)join it does one full reload, because changes made while disconnected
were missed.

The wire protocol is serializer vsn 2.0.0, with frames taken from realtime-js
(`RealtimeClient`, `RealtimeChannel`, `lib/serializer.ts`):

| Frame | Shape |
|---|---|
| heartbeat (every 25s) | `[null, ref, "phoenix", "heartbeat", {}]` |
| join | `[jr, jr, "realtime:taskbook-items", "phx_join", {config: {broadcast, presence, postgres_changes: [...], private: false}, access_token}]` |
| token rotation | `[jr, ref, topic, "access_token", {access_token}]` |
| change | `[jr, null, topic, "postgres_changes", {ids, data: {type, record, old_record, ...}}]` |

A heartbeat that is still unanswered at the next tick closes the socket.
Reconnects back off through 1s, 2s, 5s and 10s, then stay at 10s, matching
realtime-js. The access token is re-checked on each heartbeat and pushed to
the channel when it rotates, so the server never closes the channel for an
expired JWT.

### Sessions

Supabase access tokens expire after an hour by default. Refresh tokens rotate
and are single use, and replaying a spent one revokes the whole session.
Several `tb` processes share `~/.taskbook/credentials.json` (TUI, CLI, MCP),
so refreshes are serialized with a file lock. Before refreshing, a process
re-reads the file and adopts a session that another process already rotated.
In testing, six processes hitting an expired token at the same time produced
one refresh request.

## Schema notes

- **Opaque uuid primary key.** Realtime cannot filter DELETE events and does
  not apply RLS to them, and the `old_record` it sends contains only the
  primary key. Every subscriber to the table receives every user's deletes.
  With a random uuid key, those deletes reveal nothing. The client keeps an
  `id -> (archived, key)` index, seeded on join, to recognize its own deletes.
- **`text` ciphertext columns** (base64), not `bytea`, so values round-trip
  identically through PostgREST JSON and Realtime payloads.
- **Rows over 1 MB.** Realtime's change payload limit is 1 MB. Above it,
  columns larger than 64 bytes are dropped. The client detects the missing
  ciphertext and fetches that single row by id.
- A per-user quota trigger mirrors tb-server's limit of 10,000 items per partition.

## Limitations

- The realtime websocket does not go through `HTTPS_PROXY`, because
  tokio-tungstenite has no proxy support.
- Item ids are still allocated as `max + 1` on the client. Two devices
  creating an item at the same moment can pick the same id, and the later
  write wins. The tb-server backend has the same problem.
- Broadcast and presence (shared boards, live device/agent status) are not
  implemented yet. The plan and handoff are in
  [`docs/superpowers/plans/2026-12-05-realtime-broadcast-presence.md`](superpowers/plans/2026-12-05-realtime-broadcast-presence.md). The protocol module is the extension point. Joining with
  `broadcast`/`presence` config and handling vsn 2.0.0's binary
  user-broadcast frames (kinds 3 and 4) is what remains.

## End-to-end test

`src/supabase/e2e_tests.rs` is an `#[ignore]`d test that runs against a live
stack, for example `supabase start`. It drives the `tb` binary as two devices
of one user plus a second user, and checks the per-row Realtime behavior
described above. See the module docs for the environment variables it needs.
