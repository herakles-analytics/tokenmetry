-- The self-hosted ledger, version 1. Instants are milliseconds since the Unix epoch in
-- UTC, days are 'YYYY-MM-DD' text. Labels and project ids are never empty, so the unique
-- keys below can treat null as ''.

create table installation (
  singleton integer primary key check (singleton = 1),
  id text not null unique,
  organization_name text not null,
  created_at integer not null
);

create table devices (
  id text primary key,
  tenant_id text not null,
  name text not null,
  token_sha256 blob not null unique check (length(token_sha256) = 32),
  created_at integer not null,
  revoked_at integer,
  unique (tenant_id, name)
);

create table read_tokens (
  tenant_id text not null,
  name text not null,
  token_sha256 blob not null unique check (length(token_sha256) = 32),
  created_at integer not null,
  revoked_at integer,
  primary key (tenant_id, name)
);

create table usage_events (
  device_id text not null references devices(id),
  event_id text not null,
  source text not null check (source in ('claude_code', 'codex')),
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

create index usage_events_occurred_at on usage_events (occurred_at);

create table rolled_up_events (
  device_id text not null references devices(id),
  event_id text not null,
  project_id text,
  scope_known integer not null check (scope_known in (0, 1)),
  primary key (device_id, event_id)
);

create table usage_daily (
  day text not null,
  device_id text not null references devices(id),
  source text not null check (source in ('claude_code', 'codex')),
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

create unique index usage_daily_key on usage_daily (
  day, device_id, source, model, coalesce(project_id, ''), attribution,
  coalesce(effort, ''), coalesce(skill, ''), coalesce(agent, ''), coalesce(query_source, '')
);

create table usage_time_buckets (
  device_id text not null references devices(id),
  time_basis text not null check (time_basis in ('occurred', 'ingested')),
  bucket_start integer not null check ((bucket_start - 946684800000) % 900000 = 0),
  source text not null check (source in ('claude_code', 'codex')),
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

create unique index usage_time_buckets_key on usage_time_buckets (
  device_id, time_basis, bucket_start, source, model, coalesce(project_id, ''), attribution
);

-- Global list prices. A null effective_from applies from the beginning of time.
create table model_prices (
  model text not null,
  effective_from integer,
  input_usd_per_mtok real not null check (input_usd_per_mtok between 0 and 10000),
  cached_input_usd_per_mtok real not null check (cached_input_usd_per_mtok between 0 and 10000),
  cache_write_usd_per_mtok real not null check (cache_write_usd_per_mtok between 0 and 10000),
  output_usd_per_mtok real not null check (output_usd_per_mtok between 0 and 10000),
  long_context_threshold integer check (long_context_threshold between 1 and 1000000000),
  long_context_input_multiplier real check (long_context_input_multiplier between 1 and 100),
  long_context_cache_multiplier real check (long_context_cache_multiplier between 1 and 100),
  long_context_output_multiplier real check (long_context_output_multiplier between 1 and 100),
  source_url text not null,
  checked_on text not null,
  check (
    (long_context_threshold is null) = (long_context_input_multiplier is null)
    and (long_context_threshold is null) = (long_context_cache_multiplier is null)
    and (long_context_threshold is null) = (long_context_output_multiplier is null)
  )
);

create unique index model_prices_key on model_prices (model, coalesce(effective_from, -9223372036854775808));

create table projects (
  tenant_id text not null,
  id text not null,
  name text not null,
  company text,
  -- A JSON array of repository addresses, in the order they were given.
  repositories text not null,
  primary key (tenant_id, id)
);
