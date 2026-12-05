-- taskbook-rs Supabase backend schema.
--
-- One row per item, ciphertext only: `data`/`nonce` are base64 of the
-- AES-256-GCM output produced client-side (same scheme as tb-server). The
-- project never sees plaintext or the key.
--
-- Design constraints from Supabase Realtime `postgres_changes`:
--   * DELETE events cannot be filtered and are NOT checked against RLS: every
--     subscriber to this table receives every delete, with `old_record`
--     reduced to the primary key. The primary key is therefore an opaque
--     random uuid, so other users' deletes reveal nothing about them (a
--     composite key of (user_id, item_key, archived) would leak user ids and
--     item ids to every subscriber). Clients map id -> item themselves.
--   * data/nonce are `text`, not `bytea`: they then round-trip identically
--     through PostgREST JSON and Realtime WAL payloads (no `\x` hex decoding).
--   * Rows over the 1 MB change-payload limit arrive with columns > 64 bytes
--     dropped; the client re-fetches such rows by id.

create table if not exists public.items (
  id          uuid primary key default gen_random_uuid(),
  user_id     uuid not null default auth.uid() references auth.users (id) on delete cascade,
  item_key    text not null check (char_length(item_key) between 1 and 64),
  archived    boolean not null default false,
  data        text not null check (char_length(data) <= 1400000),
  nonce       text not null check (char_length(nonce) <= 24),
  created_at  timestamptz not null default now(),
  updated_at  timestamptz not null default now(),
  -- Upsert target (PostgREST on_conflict=user_id,archived,item_key); also the
  -- index for "all my active/archived items".
  constraint items_user_partition_key unique (user_id, archived, item_key)
);

create or replace function public.items_touch_updated_at()
returns trigger
language plpgsql
set search_path = ''
as $$
begin
  new.updated_at := now();
  return new;
end;
$$;

drop trigger if exists items_touch_updated_at on public.items;
create trigger items_touch_updated_at
  before update on public.items
  for each row execute function public.items_touch_updated_at();

-- Row level security: a user sees and writes only their own rows. Realtime
-- evaluates the SELECT policy per subscriber for INSERT/UPDATE events.
alter table public.items enable row level security;

drop policy if exists items_select_own on public.items;
create policy items_select_own on public.items
  for select to authenticated
  using ((select auth.uid()) = user_id);

drop policy if exists items_insert_own on public.items;
create policy items_insert_own on public.items
  for insert to authenticated
  with check ((select auth.uid()) = user_id);

drop policy if exists items_update_own on public.items;
create policy items_update_own on public.items
  for update to authenticated
  using ((select auth.uid()) = user_id)
  with check ((select auth.uid()) = user_id);

drop policy if exists items_delete_own on public.items;
create policy items_delete_own on public.items
  for delete to authenticated
  using ((select auth.uid()) = user_id);

revoke all on table public.items from anon;
grant select, insert, update, delete on table public.items to authenticated;

-- Per-user cap mirroring tb-server's MAX_ITEMS_PER_CATEGORY (10k per partition).
-- Upserts arrive as INSERT ... ON CONFLICT DO UPDATE, and BEFORE INSERT
-- triggers fire before the conflict is resolved, so an edit to an existing
-- row passes through here too. Only rows that would be new count against
-- the cap.
create or replace function public.items_enforce_quota()
returns trigger
language plpgsql
set search_path = ''
as $$
begin
  if exists (select 1 from public.items
             where user_id = new.user_id and archived = new.archived
               and item_key = new.item_key) then
    return new;
  end if;
  if (select count(*) from public.items
      where user_id = new.user_id and archived = new.archived) >= 10000 then
    raise exception 'too many items: maximum is 10000 per partition'
      using errcode = 'check_violation';
  end if;
  return new;
end;
$$;

drop trigger if exists items_enforce_quota on public.items;
create trigger items_enforce_quota
  before insert on public.items
  for each row execute function public.items_enforce_quota();

-- Publish changes to Realtime.
do $$
begin
  if not exists (
    select 1 from pg_publication_tables
    where pubname = 'supabase_realtime' and schemaname = 'public' and tablename = 'items'
  ) then
    alter publication supabase_realtime add table public.items;
  end if;
end;
$$;
