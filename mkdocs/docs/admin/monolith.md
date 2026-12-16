# Monolith Deployment

The `micromegas-monolith` binary runs all four roles — ingestion, FlightSQL, maintenance, and web app — in a single process. It shares one Tokio runtime, one data-lake connection, and one LakehouseContext across all roles, and shuts everything down cleanly on `SIGTERM`.

This deployment mode targets workstations, laptops, CI, and any single-machine setup where you want observability without running four separate services.

## Quick start with Docker Compose

!!! note "Compose version"
    Requires Docker Compose v2.23.1+ (for the compose file's inline `configs.content` DB-init block).

```bash
# from the docker/ directory
docker compose -f docker-compose.monolith.yaml up
```

The compose file starts PostgreSQL and the monolith. The web app is at `http://localhost:3000`, the ingestion endpoint at `http://localhost:9000`, and FlightSQL at `localhost:50051`.

## Quick start with the local start script

```bash
python3 local_test_env/ai_scripts/start_services.py --monolith
```

Builds `micromegas-monolith` from source and starts it together with PostgreSQL. Logs are written to `/tmp/monolith.log`.

## Running the binary directly

```bash
# from the rust/ directory
cargo run --bin micromegas-monolith -- \
  --roles all \
  --ingestion-listen-addr 127.0.0.1:9000 \
  --frontend-dir ../analytics-web-app/dist \
  --disable-auth
```

## Environment variables

| Variable | Required | Description |
|---|---|---|
| `MICROMEGAS_SQL_CONNECTION_STRING` | Yes (lake roles) | PostgreSQL for the data lake. Also read by the `web` role to open its own small pool backing **all three** key/grant-management route groups (`/api/ingestion-api-keys*`, `/api/analytics-api-keys*`, `/api/audience-grants*` — the same pool serves all three tables, see [API Keys](api-keys.md)) — a `--roles web`-only monolith never runs the migrations itself, so the target telemetry DB must already have had ingestion or a lakehouse-role monolith run against it at least once, or those routes fail at request time with an opaque `500` |
| `MICROMEGAS_OBJECT_STORE_URI` | Yes (lake roles) | Object store URI (`file://`, `s3://`, `gs://`, `az://`; see [Object Storage](object-storage.md)) |
| `MICROMEGAS_DB_MAX_CONNECTIONS` | No | Maximum size of the PostgreSQL connection pool (default `32`), shared by all roles that use the data lake. Each in-progress [on-demand](materialized-views.md#on-demand-views) extract, and each in-progress extract of a per-process view (`measures`, `log_entries`, ...), holds one connection for its whole duration. The sum over every replica and service must fit under the server's `max_connections` |
| `MICROMEGAS_APP_SQL_CONNECTION_STRING` | Yes (web role) | PostgreSQL for the web app |
| `MICROMEGAS_WEB_CORS_ORIGIN` | Yes (web role) | Allowed CORS origin (e.g. `http://localhost:3000`) |
| `MICROMEGAS_BASE_PATH` | Yes (web role) | URL prefix (e.g. `/` or `/micromegas`) |
| `MICROMEGAS_MONOLITH_ROLES` | No | Comma-separated roles or `all` (default: `all`) |
| `MICROMEGAS_INGESTION_LISTEN_ADDR` | No | Ingestion HTTP bind address (default: `127.0.0.1:8081`) |
| `MICROMEGAS_FLIGHTSQL_LISTEN_ADDR` | No | FlightSQL bind address (default: `0.0.0.0:50051`) |
| `MICROMEGAS_WEB_LISTEN_ADDR` | No | Web server bind address (default: `0.0.0.0:3000`). The deprecated `MICROMEGAS_PORT` still works on its own, but setting both is a startup error |
| `MICROMEGAS_SHUTDOWN_GRACE_PERIOD_SECONDS` | No | Drain timeout on `SIGTERM` (default: `25`) |
| `MICROMEGAS_PUBLIC_VIEW_SETS` | No | Env fallback for the `public_view_sets` [setting](authorization.md#settings) (a stored value wins). Comma-separated view-set names `OwnershipRewrite` skips entirely (no audience filtering) — an operator-responsibility allowlist for genuinely aggregated/non-PII view sets only; unset (empty) by default |
| `MICROMEGAS_DEFAULT_AUDIENCE` | No | The deployment's default audience (default `public`): what the `web` role's ingestion-key mint route falls back to when a request supplies none — see [What audience does a key carry](api-keys.md#what-audience-does-a-key-carry) — *and* the audience the ingestion role stamps a credential with no bound audience with at write time. One knob for all of it, read unprefixed, joining the list in the note below. See [Audience stamping](authorization.md#audience-stamping) |
| `MICROMEGAS_RETENTION_DAYS` | No | **Deprecated**, removed in the next release: store the `retention_days` [setting](authorization.md#settings) instead. Fallback for it (a stored value wins), maintenance role. Raw payloads and partitions older than this many days are deleted (default `90`, range `1` to `36500`). See [Retention](maintenance.md#retention) |
| `MICROMEGAS_SELF_SERVICE_MINT` | No | Env fallback for the `self_service_mint` setting. Off (`false`) by default. Lets a non-admin caller mint their own ingestion key (a matching `mint` grant, or a lazy claim of a brand-new audience) and gates `GET .../audience-grants/my-audiences` for non-admin callers, plus non-admin audience-grant create/delete and `GET .../audience-grants/visible`'s non-admin narrowing — see [Self-service mint](authorization.md#self-service-ingestion-key-mint) |
| `MICROMEGAS_SELF_SERVICE_MAX_CLAIMS_PER_CALLER` | No | Env fallback for the `self_service_max_claims_per_caller` setting. Caps how many distinct audiences one non-admin caller may lazily claim (default `25`) |
| `MICROMEGAS_SELF_SERVICE_MAX_KEYS_PER_CALLER` | No | Env fallback for the `self_service_max_keys_per_caller` setting. Caps how many live keys one non-admin caller may hold at once (default `100`) |
| `MICROMEGAS_SELF_SERVICE_MAX_GRANTS_PER_CALLER` | No | Env fallback for the `self_service_max_grants_per_caller` setting. Caps how many rows one non-admin caller may have created in `audience_grants`, counted across every audience/axis/selector but excluding the caller's own `user:<email>` rows (those are claim/self-access rows, not shares) (default `50`) |
| `MICROMEGAS_DATAFUSION_MEMORY_BUDGET_MB` | No | Query engine memory budget in MB; unset means an unbounded pool (the local-development default). This **is** set in real deployments — each FlightSQL query gets its own `ScopedMemoryPool` wrapper over this shared budget, and its peak usage is reported per query as `peak_memory_bytes` in the [query audit log](../query-guide/query-audit-log.md). Merge scans (running under the monolith's maintenance role) open one reader per source file group -- one reader total for the concatenating path, or one per input partition for the ordered sort-merge path -- so merge memory does not scale with host core count |
| `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB` | No | Env fallback for the `parquet_row_group_flush_mb` [setting](authorization.md#settings) (a stored value wins). Size in MB at which the in-progress parquet row group is flushed when a partition is written (default 100; 0 means the default). It bounds the in-memory row-group buffer to about this size plus one eighth of it, and the previously flushed row group can still be held while it uploads, so peak writer memory is roughly twice this value. This buffer is not accounted against `MICROMEGAS_DATAFUSION_MEMORY_BUDGET_MB`. Lowering it trades memory for smaller row groups |
| `MICROMEGAS_DATAFUSION_MAX_TEMP_DIRECTORY_MB` | No | Cap on total spill-file bytes across all concurrent queries, in MB; default 100 GB (DataFusion's own default), far larger than a typical container's local disk. Exceeding the cap fails whichever query's spill write pushes past it — not necessarily the query that consumed most of the budget |
| `MICROMEGAS_ADMISSION_BUDGET_GB` | No | Per-process budget of [query admission](flight-sql.md#query-admission), in GB of estimated scan bytes; decimals allowed (e.g. `0.5`). Unset disables admission, and queries are only measured. A value that does not parse fails startup |
| `MICROMEGAS_ADMISSION_MIN_COST_MB` | No | Floor charged per query so a query with no scan cost still occupies a slot; default `8`. Read only when the budget is set |
| `MICROMEGAS_ADMISSION_MAX_PER_IDENTITY_GB` | No | The most scan cost one identity may hold in flight, in GB, decimals allowed; default 80% of the budget. Read only when the budget is set |
| `MICROMEGAS_ADMISSION_OPAQUE_LEAF_COST_MB` | No | Flat cost charged for a plan leaf whose scan cannot be seen at plan time, such as a trace-generating table function; default `64`. Also used to fill `estimated_scan_bytes` when admission is disabled |

!!! note "One prefix asymmetry"
    Inside the monolith, `MICROMEGAS_INGESTION_OIDC_CONFIG` (see [Authentication](#authentication)
    below) resolves under the ingestion role's own prefix, while `MICROMEGAS_DEFAULT_AUDIENCE`
    is always resolved **unprefixed**, even in-process — set the unprefixed name, not a
    `MICROMEGAS_INGESTION_`-prefixed one. Every role that builds a lakehouse (FlightSQL,
    maintenance, ingestion) reads the unprefixed name directly and has no prefixed variant at
    all; the `web` role resolves the same unprefixed name too. The env fallbacks for the six [settings](authorization.md#settings)
    (`MICROMEGAS_SELF_SERVICE_MINT`, its three per-caller bounds,
    `MICROMEGAS_PUBLIC_VIEW_SETS` and `MICROMEGAS_RETENTION_DAYS`) follow the same unprefixed convention under the monolith.

## CLI flags

| Flag | Default | Description |
|---|---|---|
| `--roles` | `all` | Enable specific roles: `ingestion`, `flightsql`, `maintenance`, `web`, or `all` |
| `--ingestion-listen-addr` | `127.0.0.1:8081` | Ingestion HTTP bind address (alias: `--listen-endpoint-http`) |
| `--flightsql-listen-addr` | `0.0.0.0:50051` | FlightSQL bind address |
| `--web-listen-addr` | `0.0.0.0:3000` | Web server bind address (deprecated: `--port`) |
| `--frontend-dir` | `/app/frontend` | Path to the built analytics web app |
| `--disable-auth` | off | Disable authentication for all roles |
| `--disable-ingestion-auth` | off | Disable auth for ingestion only (useful with OIDC on web) |
| `--no-seed-data-source` | off | Skip auto-seeding the local FlightSQL data source |
| `--retention-days` | _(unset)_ | **Deprecated**, removed in the next release: store the `retention_days` [setting](authorization.md#settings) instead. Fallback for it when no value is stored (maintenance role; default `90`); accepts `1` to `36500`. See [Retention](maintenance.md#retention) |
| `--shutdown-grace-period-seconds` | `25` | Seconds to drain before hard exit on `SIGTERM` |

See [Listen addresses](service-lifecycle.md#listen-addresses).

## Authentication

The monolith supports **per-role auth**. Ingestion (machine-to-machine) and analytics (FlightSQL + web) can be configured independently.

### No auth (development)

```bash
micromegas-monolith --disable-auth
```

### Ingestion keys via the database, OIDC for analytics

Ingestion keys live in the `ingestion_api_keys` table, minted over HTTP or
from the web app's admin pages — see [API Keys](api-keys.md).
There is no env-var alternative for ingestion or analytics keys.

```bash
export MICROMEGAS_ANALYTICS_OIDC_CONFIG='{"issuers":[{"issuer":"https://your-idp.example.com","audience":"your-client-id"}]}'
```

The prefix fallback means `MICROMEGAS_OIDC_CONFIG` works for analytics when `MICROMEGAS_ANALYTICS_OIDC_CONFIG` is not set.

### Full OIDC (web + analytics, open ingestion)

```bash
export MICROMEGAS_OIDC_CONFIG='{"issuers":[{"issuer":"https://your-idp.example.com","audience":"your-client-id"}]}'
export MICROMEGAS_STATE_SECRET="<random-secret>"
export MICROMEGAS_AUTH_REDIRECT_URI="http://localhost:3000/auth/callback"
micromegas-monolith --disable-ingestion-auth
```

Admin status comes from membership in the reserved `admins` local group (see
[Groups](groups.md)), resolved by the analytics role's own group store — the
`web` and `flightsql` roles each attach one over the shared lake connection.
The ingestion role has no admin-gated route of its own and attaches no group
store (see [API Keys](api-keys.md)).

### Key management

The ingestion role always attaches a DB-backed key store (`ingestion_api_keys`)
built from the shared lake connection, for *validating* incoming API keys —
but exposes no HTTP routes of its own to mint, list, or revoke them.
FlightSQL validates `analytics_api_keys` the same way. Minting, listing, and
revoking keys for **both** tables happens exclusively through
the `web` role's own `/api/ingestion-api-keys*` / `/api/analytics-api-keys*` /
`/api/audience-grants*` HTTP routes instead (a separate `analytics-web-srv`
process, or the monolith's own `web` role) — see
[API Keys](api-keys.md#minting-an-analytics-key-over-http).

## MCP endpoint

The `web` role also serves `/mcp` when `MICROMEGAS_MCP_ENABLED=true`; see [MCP Server](mcp.md).

## Role selection

Run only a subset of roles with `--roles` or `MICROMEGAS_MONOLITH_ROLES`:

```bash
# Ingestion + maintenance only (no web app, no FlightSQL)
micromegas-monolith --roles ingestion,maintenance

# Web + FlightSQL only (point at an existing data lake)
micromegas-monolith --roles web,flightsql
```

Valid role names: `ingestion`, `flightsql`, `maintenance`, `web`.

The `flightsql` role reads the `datafusion_config_query` setting and the `maintenance` role reads `datafusion_config_maintenance`, so the two can run different [DataFusion session config](flight-sql.md#datafusion-session-config) from one process.

## Compared to the split deployment

| | Monolith | Split services |
|---|---|---|
| Processes | 1 | 4 |
| Memory | Lower (shared lake + cache) | Higher (duplicated per role) |
| CPU scheduling | Adaptive (work-stealing across roles) | Fixed partition per service |
| Role isolation | None — shared fate | Hard — separate processes |
| HA / scale-out | No | Yes |
| Setup complexity | Low | Higher |

The monolith is the dev / personal / single-machine rung. The split deployment is the production / HA rung; both remain fully supported.

## Self-telemetry

When started with `MICROMEGAS_TELEMETRY_URL` pointing at itself, the monolith ingests its own traces and logs. The docker-compose file does this by default.

```yaml
MICROMEGAS_TELEMETRY_URL: "http://micromegas:9000"
MICROMEGAS_FLUSH_PERIOD: "5"
```
