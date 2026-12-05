-- Run with `supabase test db` (pgTAP). Covers items_enforce_quota.
begin;
select plan(3);

insert into auth.users (id) values ('00000000-0000-0000-0000-0000000000a1');

insert into public.items (user_id, item_key, archived, data, nonce)
  select '00000000-0000-0000-0000-0000000000a1', g::text, false, 'x', 'n'
  from generate_series(1, 10000) g;

-- PostgREST upserts are INSERT ... ON CONFLICT DO UPDATE; the BEFORE INSERT
-- trigger fires for them too, so an edit at the cap must not be refused.
select lives_ok(
  $$ insert into public.items (user_id, item_key, archived, data, nonce)
     values ('00000000-0000-0000-0000-0000000000a1', '5', false, 'edited', 'n')
     on conflict (user_id, archived, item_key) do update set data = excluded.data $$,
  'editing an existing item at the cap succeeds'
);

select is(
  (select data from public.items
   where user_id = '00000000-0000-0000-0000-0000000000a1' and item_key = '5'),
  'edited',
  'the edit was applied'
);

select throws_ok(
  $$ insert into public.items (user_id, item_key, archived, data, nonce)
     values ('00000000-0000-0000-0000-0000000000a1', '10001', false, 'new', 'n')
     on conflict (user_id, archived, item_key) do update set data = excluded.data $$,
  '23514',
  'too many items: maximum is 10000 per partition',
  'a new item past the cap is refused'
);

select * from finish();
rollback;
