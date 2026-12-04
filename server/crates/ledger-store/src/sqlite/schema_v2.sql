-- Version 2: the usage tables check only the shape of a client source name, not a fixed
-- list, so adding a client needs no further table rebuild. `Source` in ledger-core stays
-- the closed list of clients the server accepts. Every stored row passed the old list,
-- which the new check admits, so the copies below keep every row unchanged.
--
-- SQLite cannot alter a check constraint, so each table is rebuilt: create the new
-- table, copy its rows, drop the old one, rename, and recreate its indexes. No table
-- references these three, and the whole version runs in one transaction.

create table usage_events_v2 (
  device_id text not null references devices(id),
  event_id text not null,
  source text not null check (
    length(source) between 1 and 32 and source glob '[a-z]*' and source not glob '*[^a-z0-9_]*'
  ),
  occurred_at integer not null,
  received_at integer not null,
  ingested_at integer not null,
  session_id text,
  model text not null,
  project_id text,
  attribution text not null check (attribution in ('resource_attribute', 'workspace_path', 'unallocated')),
  input_tokens integer not null check (input_tokens >= 0),
  output_tokens integer not null check (output_tokens >= 0),
  cache_read_tokens integer not null check (cache_read_tokens >= 0),
  cache_write_tokens integer not null check (cache_write_tokens >= 0),
  reasoning_tokens integer check (reasoning_tokens >= 0),
  reported_cost_usd_micros integer check (reported_cost_usd_micros >= 0),
  effort text,
  skill text,
  agent text,
  query_source text,
  primary key (device_id, event_id),
  check ((project_id is null) = (attribution = 'unallocated'))
);

insert into usage_events_v2 select * from usage_events;
drop table usage_events;
alter table usage_events_v2 rename to usage_events;

create table usage_daily_v2 (
  day text not null,
  device_id text not null references devices(id),
  source text not null check (
    length(source) between 1 and 32 and source glob '[a-z]*' and source not glob '*[^a-z0-9_]*'
  ),
  model text not null,
  project_id text,
  attribution text not null check (attribution in ('resource_attribute', 'workspace_path', 'unallocated')),
  effort text,
  skill text,
  agent text,
  query_source text,
  events integer not null check (events > 0),
  input_tokens integer not null check (input_tokens >= 0),
  output_tokens integer not null check (output_tokens >= 0),
  cache_read_tokens integer not null check (cache_read_tokens >= 0),
  cache_write_tokens integer not null check (cache_write_tokens >= 0),
  reasoning_tokens integer not null check (reasoning_tokens >= 0),
  reported_cost_usd_micros integer check (reported_cost_usd_micros >= 0),
  events_without_cost integer not null check (events_without_cost between 0 and events),
  -- Exact atto-USD (10^-18 USD) as decimal digits: SQLite integers stop at 64 bits.
  estimated_cost_attousd text check (
    estimated_cost_attousd is null or (typeof(estimated_cost_attousd) = 'text' and estimated_cost_attousd <> ''
    and estimated_cost_attousd not glob '*[^0-9]*')
  ),
  events_without_price integer not null check (events_without_price between 0 and events_without_cost),
  check ((project_id is null) = (attribution = 'unallocated'))
);

insert into usage_daily_v2 select * from usage_daily;
drop table usage_daily;
alter table usage_daily_v2 rename to usage_daily;

create table usage_time_buckets_v2 (
  device_id text not null references devices(id),
  time_basis text not null check (time_basis in ('occurred', 'ingested')),
  bucket_start integer not null check ((bucket_start - 946684800000) % 900000 = 0),
  source text not null check (
    length(source) between 1 and 32 and source glob '[a-z]*' and source not glob '*[^a-z0-9_]*'
  ),
  model text not null,
  project_id text,
  attribution text not null check (attribution in ('resource_attribute', 'workspace_path', 'unallocated')),
  events integer not null check (events > 0),
  input_tokens integer not null check (input_tokens >= 0),
  output_tokens integer not null check (output_tokens >= 0),
  cache_read_tokens integer not null check (cache_read_tokens >= 0),
  cache_write_tokens integer not null check (cache_write_tokens >= 0),
  reasoning_tokens integer not null check (reasoning_tokens >= 0),
  reported_cost_usd_micros integer check (reported_cost_usd_micros >= 0),
  events_without_cost integer not null check (events_without_cost between 0 and events),
  -- Exact atto-USD (10^-18 USD) as decimal digits: SQLite integers stop at 64 bits.
  estimated_cost_attousd text check (
    estimated_cost_attousd is null or (typeof(estimated_cost_attousd) = 'text' and estimated_cost_attousd <> ''
    and estimated_cost_attousd not glob '*[^0-9]*')
  ),
  events_without_price integer not null check (events_without_price between 0 and events_without_cost),
  check ((project_id is null) = (attribution = 'unallocated'))
);

insert into usage_time_buckets_v2 select * from usage_time_buckets;
drop table usage_time_buckets;
alter table usage_time_buckets_v2 rename to usage_time_buckets;

create index usage_events_occurred_at on usage_events (occurred_at);

create unique index usage_daily_key on usage_daily (
  day, device_id, source, model, coalesce(project_id, ''), attribution,
  coalesce(effort, ''), coalesce(skill, ''), coalesce(agent, ''), coalesce(query_source, '')
);

create unique index usage_time_buckets_key on usage_time_buckets (
  device_id, time_basis, bucket_start, source, model, coalesce(project_id, ''), attribution
);
