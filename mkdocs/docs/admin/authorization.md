# Authorization

[Authentication](authentication.md) establishes *who* is calling. Authorization
decides *what* they may read and write.

Every telemetry row carries an opaque label — its **audience** — stamped
server-side from the credential that wrote it. A separate, editable **grant
map** says which principals may read from, and mint keys into, each audience.
Queries are filtered to the caller's own audiences.

Filtering activates whenever authentication does: an authenticated session gets
`ReadScope::Audiences` (or `ReadScope::EveryAudience` when it holds a `*`-audience read
grant), a `--disable-auth` one keeps `ReadScope::All` and reads
everything. There is no separate switch — what an identity-less caller sees is
shaped by `MICROMEGAS_DEFAULT_AUDIENCE` and the grant map.

## Configuration

The variables below marked with a setting key are the **env fallback** for a deployment
[setting](#settings): a value stored in the database wins, then the variable (for `retention_days`, the deprecated `--retention-days` flag, which also reads the variable), then the default. `retention_by_stream_tag`, `datafusion_config_query` and `datafusion_config_maintenance` have no environment variable.

| Variable | Setting key | Default | Description |
|---|---|---|---|
| `MICROMEGAS_DEFAULT_AUDIENCE` | — (env only) | `public` | Label stamped on rows whose credential carries no bound audience. Set it identically on **every** role that builds a lakehouse — FlightSQL, maintenance, monolith, **and ingestion**. |
| `MICROMEGAS_PUBLIC_VIEW_SETS` | `public_view_sets` | unset | Comma-separated view sets exempt from filtering entirely; an operator-responsibility allowlist. |
| `MICROMEGAS_SELF_SERVICE_MINT` | `self_service_mint` | `false` | Lets a non-admin mint their own ingestion key and manage grants. See [Self-service mint](#self-service-ingestion-key-mint). |
| `MICROMEGAS_SELF_SERVICE_MAX_CLAIMS_PER_CALLER` | `self_service_max_claims_per_caller` | `25` | Distinct audiences one non-admin may claim. Best-effort under concurrency. |
| `MICROMEGAS_SELF_SERVICE_MAX_KEYS_PER_CALLER` | `self_service_max_keys_per_caller` | `100` | Live keys one non-admin may hold. `list_keys`/`revoke_key` stay admin-only, so freeing a slot needs an admin. |
| `MICROMEGAS_SELF_SERVICE_MAX_GRANTS_PER_CALLER` | `self_service_max_grants_per_caller` | `50` | Rows one non-admin may have created in `audience_grants`, excluding their own `user:<email>` rows. Best-effort. |
| `MICROMEGAS_RETENTION_DAYS` | `retention_days` | `90` | Default number of days raw payloads and lakehouse partitions are kept, `1` to `36500`. **Deprecated**: this variable and the `--retention-days` flag (the same fallback) log a warning at startup and are removed in the next release; store `retention_days` as a setting instead. The companion setting `retention_by_stream_tag` (a map from stream tag to days or `"forever"`) has no environment variable. See [Retention](maintenance.md#retention). |
| `MICROMEGAS_PARQUET_ROW_GROUP_FLUSH_MB` | `parquet_row_group_flush_mb` | `100` | Size in MB at which the in-progress parquet row group is flushed when a partition is written; `0` means the default. Peak writer memory is roughly twice this value, since the previously flushed row group can still be held while it uploads. Lowering it trades memory for smaller row groups. Read by every role that writes partitions (maintenance and FlightSQL). |
| `MICROMEGAS_AUTH_CACHE_TTL_SECONDS` | — (env only) | `60` | Snapshot lifetime for the grant, API-key, group, and settings stores. Flat and unprefixed — no role-scoped form, including on the monolith. |

## Settings

The variables above that have a setting key, plus `retention_by_stream_tag`, `datafusion_config_query`, `datafusion_config_maintenance` and `deployment_notes` (settings with no environment variable), can be changed at runtime from
**Admin → Settings** in the web app, with no restart. A stored value lives in the
`settings` table of the telemetry database and is read by every service through the same
whole-table snapshot cache as the grant and group stores. Resolution order, per key:

1. the value stored in the database;
2. the environment variable (the fallback), where the setting has one; for `retention_days` the
   `--retention-days` flag takes this tier, falling back to the variable itself;
3. the built-in default.

A change reaches every replica within one cache refresh (`MICROMEGAS_AUTH_CACHE_TTL_SECONDS`,
60 s by default), not immediately. **Reset** on the page deletes the stored value, so the key
reverts to its environment variable, flag or default, where one exists (`retention_by_stream_tag`, `datafusion_config_query` and `datafusion_config_maintenance` have no environment variable and revert to no overrides; `deployment_notes` reverts to empty notes). Every change is recorded in the
[control-plane audit log](control-plane-audit-log.md) as `set_setting` / `reset_setting`.

`deployment_notes` holds a markdown document about this deployment, served to every caller by [`deployment_notes()`](functions-reference.md#deployment_notes) and read by the `micromegas-query` skill.

`datafusion_config_query` and `datafusion_config_maintenance` hold DataFusion session config overrides for the FlightSQL and maintenance services (see [DataFusion session config](flight-sql.md#datafusion-session-config)). A write is rejected if DataFusion rejects an entry. A stored entry that DataFusion rejects after an upgrade is skipped with a warning instead of failing the whole settings load.

If an environment variable is set for a key that also has a stored value, the service logs
`<VAR> is set but ignored: settings.<key> is stored` at startup, since the variable has no effect. A stored `retention_days` that shadows an explicit `--retention-days` flag is not reported.
A stored value that fails validation makes the whole settings load fail, so the service keeps
serving the last good snapshot and, on a cold start, returns a retryable 503. The maintenance daemon reads settings too: when they cannot be loaded it skips payload deletion and keeps running the rest of the hourly task. A malformed `retention_by_stream_tag` fails the settings load for every service. The telemetry
database must be on schema v12 or later for the `settings` table to exist.

## Audiences and Grants

An audience is an opaque label on data — `public`, `team-alpha`,
`payments-svc` — not an encoding of any principal's identity. Who may use it
is separate configuration: rows in the [`audience_grants`](#the-grant-store)
table, each an `(audience, axis, selector)` triple.

```bash
micromegas-grants --url https://analytics.example.com create team-alpha read group:eng
```

Audience names are `[A-Za-z0-9_-]{1,255}`, case-sensitive, with no
normalization. The two axes are independent: `read` grants visibility, `mint`
grants authority to issue an ingestion key bound to the audience. Neither
implies the other.

A grant's audience may also be `*`, meaning **every audience,
including ones created after the grant**. It is `read` axis only, admin only to
create, and never combined with the `*` selector. It lets an analytics key (or a
user or group) read the whole lake without being admin and without one grant per
audience:

```bash
micromegas-grants --url https://analytics.example.com create '*' read key:<key_id>
```

Quote the `*` so the shell does not expand it. A caller holding it is filtered to
"any stamped audience"; `'global'` partition rows still need admin.

| Selector | Matches |
|---|---|
| `*` | any authenticated principal |
| `user:<email>` | the caller's `email` claim |
| `group:<g>` | members of local group `g`, transitively (see [Groups](groups.md)) |
| `key:<key_id>` | the analytics API key with that `key_id` (canonical lowercase hyphenated UUID). `read` axis only |

- **No self-audience rule.** A caller is never granted an audience for being
  named like one — an API key named `team-alpha` does not read `team-alpha`. A
  personal audience is an ordinary audience with an ordinary grant.
- **Re-sharing is a grants edit, never a restamp.** A stamped audience value
  never changes; adding a `read` selector for `team-alpha` applies to
  already-ingested data immediately, bounded by the cache TTL.
- Users see their own grants, and share/mint, from the Audience Access page
  (`/audiences`, open to every authenticated user — see
  [`web-app.md`](web-app.md#audience-access)) or via
  [`list_audience_grants()`](#list_audience_grants).

### `public`

`public` has no built-in read grant. A fresh deployment's DB grant store ships
with `('public', 'read', '*')` inserted, which is the whole of why it is
universally readable; delete the row and it stops being.

A caller with no identity of its own — an API key, or an OIDC token with no
`email` claim — matches that `*` selector like any other principal. An
analytics API key additionally matches its own `key:<key_id>` grants and the
`group:` grants of every group it is a member of (see
[Groups](groups.md#analytics-api-keys-as-members)). Keys never mint and never
become admin through membership.
`MICROMEGAS_DEFAULT_AUDIENCE`'s default of `public` is the write-side half: it
is what puts such a caller's data under that same label.

### Worked profiles

**Open** — everyone reads everything. Nothing to configure: the default
audience is `public` and its seeded `('public', 'read', '*')` row covers it.

**Privacy** — a team's data stays inside the team. Point the default at a label
nobody is granted, so anything that omits an audience is invisible rather than
published, and name the audience explicitly on every key you mint:

```bash
export MICROMEGAS_DEFAULT_AUDIENCE=unassigned
micromegas-grants --url https://analytics.example.com create team-alpha read group:eng
```

**Personal audience** with mint authority (`read` is a separate grant):

```bash
micromegas-grants --url https://analytics.example.com create alice-laptop mint user:alice@example.com
micromegas-grants --url https://analytics.example.com create alice-laptop read user:alice@example.com
```

Set a custom `MICROMEGAS_DEFAULT_AUDIENCE` and it needs a grant row of its own
before the `self_service_mint` setting (env fallback `MICROMEGAS_SELF_SERVICE_MINT`) goes on — nothing seeds one, and a
non-admin could otherwise claim the name (see
[self-service mint](#self-service-ingestion-key-mint)).

## Audience stamping {#audience-stamping}

`processes`, `streams`, and `blocks` each carry their own `audience` column,
written from the authenticated ingestion credential — never trusted from the
client payload.

- Ingestion strips any client-supplied `micromegas.*` property and stamps at
  insert time. Each row's stamp is the credential that wrote *that* row, never
  derived from the `process_id`/`stream_id` it points at.
- A DB-backed `ingestion_api_keys` row's bound audience is stamped as-is. A
  credential with none — OIDC token or no auth provider — is stamped with
  `MICROMEGAS_DEFAULT_AUDIENCE`.
- **Client self-stamping has no effect.** To get its own label a producer needs
  a DB ingestion key bound to that audience.
- `log_entries`, `measures`, `otel_histograms`, and `log_stats` inherit the owning block's stamp.
- A stamped audience is immutable: there is no `UPDATE processes` path.

**OTLP `process_id` is audience-scoped**, so two audiences posting identical
resource attributes never collapse onto one process. Each audience gets its own
id namespace and the deployment default owns the un-salted one, which has two
consequences:

- A key explicitly bound to a label *equal to* the default moves into the
  un-salted namespace, appearing as a new process row; its earlier data keeps
  the old id. Rotating a key to a different audience splits a producer's
  history across two ids the same way.
- Flipping the default can leave unaudienced traffic presenting an un-salted
  `process_id` against rows stamped under the old label, which registration
  rejects (below) until those rows age out.

### Registration conflicts

`insert_process`/`register_otel_process` reject a same-`process_id`,
different-audience re-registration with a 403, and
`insert_stream`/`register_otel_stream` do the same per `stream_id`. Clearing a
wrongly-registered id means deleting the row by hand (`DELETE FROM processes
WHERE process_id = ...`); `delete_empty_processes` only reclaims it once it has
no streams and retention has elapsed.

## Query-time audience filtering {#query-time-audience-filtering}

Two layers narrow reads under a `ReadScope::Audiences` (or `ReadScope::EveryAudience`) session.
Under `EveryAudience`, a caller holding a `*` read grant is filtered to "any stamped audience":
the membership test becomes `audience IS NOT NULL` instead of `audience IN (...)`, and
`'global'` partition rows still need admin or a public view set.

**Row-level** (`OwnershipRewrite`) injects an audience predicate into every
`MaterializedView`-backed plan, so a caller sees only rows whose own `audience`
column resolves to one of their audiences — `processes`, `streams`, `blocks`,
`log_entries`, `measures`, `otel_histograms`, `log_stats`.

**Call-level** (`AudienceGuard`) covers five arg-addressed functions:
`view_instance`, `process_spans`, `perfetto_trace_chunks`, `parse_block`,
`get_payload`. A call fails with a not-found-shaped error unless its id argument
names a process or stream in one of the caller's audiences. `list_partitions()` and `view_partitions_for_insert_range(...)`
silently omit every row that isn't theirs — except `'global'` rows, which an audience-scoped
admin holding no grant on anything still sees, via `AudienceGuard::global_rows_visible`'s
`lakehouse_admin` arm (an accepted carve-out: it rides on the same `lakehouse_admin` boolean as
the mutating-function registration gate below, so a caller who can already
retire/regenerate a global file can also see it — no new authority, no new knob).

For `net_spans`, `otel_spans`, `images`, `async_events`, and `thread_spans` —
no `audience` column, reachable only through `view_instance(...)` — call-level
is the *only* enforcement. Elsewhere row-level already covers the scan.

Two exemptions from `view_instance`'s guard:

- `'global'` instances, which have nothing to materialize and whose rows
  row-level filtering covers one at a time. This is a different rule from
  `list_partitions()`'s `'global'`-row visibility, which gates partition
  *metadata* rather than the rows of the file.
- View sets in the `public_view_sets` setting (env fallback `MICROMEGAS_PUBLIC_VIEW_SETS`), every row of which is already
  readable.

**Freshness differs between the layers.** Row-level reads the
daemon-materialized parquet snapshot, so a process the maintenance role hasn't
caught up on is invisible to everyone, its owner included. Call-level reads
Postgres, so it is fresher for a just-ingested process but denies once retention
has deleted the Postgres row, even if a compacted partition of its data
survives. Both resolve a row's stamp identically — the only skew is this timing.

## Admin-gated lakehouse functions {#admin-gated-lakehouse-functions}

Ten functions are gated on admin-ness rather than audience:
`retire_partitions`, `materialize_partitions`, `regenerate_partitions`,
`retire_partition_by_file`, `retire_partition_by_metadata`, the [query deny
list](functions-reference.md#query-deny-list)'s `list_query_denials`,
`deny_queries`, `remove_query_denial`, and
[`list_view_set_definitions`](functions-reference.md#list_view_set_definitions), and
[`check_view_merge`](functions-reference.md#check_view_mergeddl). A
non-admin does not get them registered at all, so a call reads as "function
not found". `CREATE`/`DROP MATERIALIZED VIEW` (see [Materialized
Views](materialized-views.md)) is gated by this same admin check, applied
directly rather than through function registration, since view DDL is
intercepted ahead of the normal query path — and it is a *read* carve-out too, stronger than the
other admin-gated sites; see below.

Admin-ness is transitive membership in the reserved `admins` local group — see
[Groups](groups.md) and [Authentication → Admin
Privileges](authentication.md#admin-privileges).

!!! warning "Deployment-wide, not per-audience"
    None of the ten filters by audience: an admin can retire any audience's
    partitions and deny every query. A fresh deployment's `admins` group holds
    a wildcard `('admins', '*')` member, which makes **every** authenticated
    caller admin until an operator takes over — `micromegas-groups add admins
    user:<you>`, then `remove admins '*'`.

Two further `is_admin`-gated sites are accepted, narrower carve-outs on the data plane, not
covered by the narrowing below: `bulk_ingest` (`flight_sql_service_impl.rs`) writes the
`audience` column verbatim under an `is_admin` gate — its purpose is cross-audience replication
of a lake already stamped at origin, which per-audience grants cannot express, and it grants no
*read* — and `AudienceGuard::global_rows_visible`'s `lakehouse_admin` arm, noted above.

`CREATE`/`DROP MATERIALIZED VIEW` is a **read** carve-out, and the strongest of the three admin-gated
DDL/lakehouse sites: the resulting view's own queries are planned and materialized under
`CallerContext::maintenance()` (`ReadScope::All`), so its author sees every audience regardless of
their own read scope, not merely the ability to issue the `CREATE`/`DROP` itself.

## DDL-defined materialized views and audience

A [DDL-defined materialized view](materialized-views.md) is filtered by the same two
`OwnershipRewrite` branches as the code-driven views listed above: its extract query must project
either an `audience` column (preferred, filtered directly) or a `process_id` column (resolved to
an audience per-process via `MAX(audience)` — coarser, and wrong for a process whose rows span
two audiences). This is enforced at `CREATE` time, not left to fail silently at query time.

## Self-service ingestion key mint {#self-service-ingestion-key-mint}

`POST {base_path}/api/ingestion-api-keys` is not purely admin-gated: a `mint`
grant is the authorization instead, resolved per request by a point query
against `audience_grants`, never a cached snapshot. Gated behind
the `self_service_mint` setting (env fallback `MICROMEGAS_SELF_SERVICE_MINT`), off by default, along with three per-caller
caps — see [Configuration](#configuration). The knob also gates `GET
.../audience-grants/my-audiences` for non-admins, non-admin grant
create/delete, and `GET .../audience-grants/visible`'s non-admin narrowing.

- **`public` ships mintable.** A fresh deployment holds `('public', 'mint',
  '*')`, so with the knob on any authenticated non-admin can mint a
  `public`-bound key with no admin step. The row confers nothing while the knob
  is off. Remove it (`micromegas-grants delete public mint '*'`, or Audience
  Access → `public` → Mint → Remove) to require a per-caller grant. A
  deployment with a custom default still gets the literal `public` row.
- **Every caller claims.** A caller — admin or not — who names a brand-new,
  never-granted audience *explicitly* claims it inside the same transaction
  that mints the key, writing `user:<email>` rows on **both** axes. Any
  existing grant row — admin-created, self-claimed, or another caller's
  in-flight claim — makes a matching grant required instead; `is_admin`
  confers none. The response's `claimed` field reports whether this call is
  what created it. An admin with no email is unaffected.
- `public` and the deployment's `MICROMEGAS_DEFAULT_AUDIENCE` can never be
  *claimed*, which is distinct from being *mintable*. A deployment running a
  custom `MICROMEGAS_DEFAULT_AUDIENCE` needs a one-time `mint` grant on it —
  `micromegas-grants create <audience> mint '*'` (or a narrower selector) —
  before its first default-audience mint; the service logs a startup `warn!`
  when that grant is missing.

`micromegas-setup-telemetry` wraps login, mint, and printing the
`OTEL_EXPORTER_OTLP_*` env vars:

```bash
# Existing grant (resolved via GET .../my-audiences if --audience is omitted):
micromegas-setup-telemetry --url https://analytics.example.com --name my-laptop \
    --audience alice-laptop

# Fresh claim of an audience of your own. --user-audience composes the name under a
# prefix derived server-side from your email -- the same command works for an admin
# and a non-admin caller alike.
micromegas-setup-telemetry --url https://analytics.example.com --name ci-runner \
    --user-audience ci-runner

eval "$(micromegas-setup-telemetry --url https://analytics.example.com --name my-laptop)"

# PowerShell equivalent (--format is never inferred from the OS -- pass it explicitly):
micromegas-setup-telemetry --url https://analytics.example.com --name my-laptop `
    --format powershell | Invoke-Expression
```

See [`python-api.md`](../query-guide/python-api.md#micromegas-setup-telemetry)
for the CLI reference and [`api-keys.md`](api-keys.md) for the mint route's
error shapes (`FORBIDDEN`, `UNAVAILABLE`, `UNAUTHENTICATED`,
`CLAIM_CONTENDED`).

## The grant store {#the-grant-store}

Grants live in the `audience_grants` Postgres table, managed over HTTP with no
redeploy:

```sql
CREATE TABLE audience_grants (
  audience   VARCHAR(255) NOT NULL,
  axis       VARCHAR(4) NOT NULL,
  selector   VARCHAR(255) NOT NULL,
  created_at TIMESTAMPTZ NOT NULL,
  created_by VARCHAR(255) NOT NULL,
  PRIMARY KEY (audience, axis, selector)
);
```

Each flight-sql process — standalone, or the monolith's role — holds one
whole-table snapshot; it is the sole source `AudienceReadPolicy`/
`AudienceMintPolicy` resolve the `read`/`mint` axes from at request time.
`analytics-web-srv` is the write surface only; it caches nothing.

The audience, axis, and selector have no database constraint: they are validated
in code only, by the routes on write and again on every snapshot load. A
malformed row written directly is skipped with a warning and counted in the
`audience_grant_skipped_row_count` metric; it no longer fails the snapshot, so
one bad row cannot take reads down. Delete or fix the row to stop the warnings.

### Routes

| Route | Body / result |
|---|---|
| `POST {base_path}/api/audience-grants` | `{"audience","axis","selector"}` → 201 created or 200 already existed, returning the row |
| `DELETE {base_path}/api/audience-grants?audience=&axis=&selector=` | 204, or 404/403. Query params, not path segments, since a `group:<id>` selector may contain `/` |
| `GET {base_path}/api/audience-grants/visible` | The rows the caller may see — backs the Audience Access page's list |
| `GET {base_path}/api/audience-grants/my-audiences` | Any authenticated caller. `{"is_admin","audiences","mint_prefix","email","held_pairs","groups"}` — audiences whose `mint` selector matches this caller, a namespace prefix a name is minted under via `micromegas-setup-telemetry --user-audience`, the `"{audience}:{axis}"` pairs held via an identity selector (populated for an admin the same as anyone else), and the caller's transitive group closure |

There is no paginated `GET` over the whole collection; arbitrary rows come from
[`list_audience_grants()`](#list_audience_grants) -- both of these show the *current* state only.
For who changed a grant, and when, see the
[control-plane audit log](control-plane-audit-log.md).

`micromegas-grants` wraps the two write routes:

```bash
micromegas-grants --url https://analytics.example.com create team-alpha read group:eng
micromegas-grants --url https://analytics.example.com delete team-alpha read group:eng
```

### Write gate

An admin acts unconditionally here — unchanged by the data-plane narrowing above, because this
is grant *administration*: creating/deleting a row in the store, not exercising the access a row
grants. A non-admin is admitted only with
the `self_service_mint` setting (env fallback `MICROMEGAS_SELF_SERVICE_MINT`) on, then constrained per call:

- **Create**: the `*` audience (all audiences) is refused with 400 on the `mint` axis and
  with the `*` selector (`(*, read, *)` would let every principal read every audience), and
  with 403 for a non-admin, checked before `caller_holds_pair`. Otherwise `selector` must be `user:`/`group:`/`key:`, never `*` — a caller who can
  read an audience must not be able to open it to every principal. The caller
  must **hold** `(audience, axis)` via an identity selector. Delegation is per
  axis: a `read` grant shares `read`, a `mint` grant shares `mint`, neither
  confers the other. A `group:X` naming a nonexistent group is refused with 404.
  Sharing with an analytics key (`key:<key_id>`, `read` axis only; 400 on
  `mint`) follows the same hold rule, and a key id that names no live
  analytics key is refused with 404.
- **Delete**: the row must be the caller's own `user:<email>` row ("remove my
  access", never offered for `group:`/`*`), or one they created — except their
  own `mint`/`user:<email>` row, which is the claim marker
  `max_claims_per_caller` counts from and only an admin can remove. A
  nonexistent row is 404; an existing one matching no condition is 403.

### `list_audience_grants()`

A caller-scoped table function over `audience_grants`, registered for **every**
authenticated caller — a SQL auditing surface over grant *administration*, not a data read, and
unchanged by the data-plane narrowing above. No arguments;
filter with `WHERE`. Columns: `audience`, `axis`, `selector`, `created_at`,
`created_by`.

```bash
micromegas-query --all "SELECT * FROM list_audience_grants() WHERE audience = 'team-alpha'"
```

An admin sees every row. A non-admin sees every grant on each `(audience, axis)`
pair they hold a matching grant on — deliberately wider than "rows whose
selector matches me": if you may read `team-alpha`, you may see who else may. A
non-admin with an empty selector set sees nothing; maintenance callers and
`--disable-auth` requests count as admin.

Unlike `GET .../visible`, this always applies the held-pair rule, knob or no
knob — it runs in `flight-sql-srv`, which cannot see `analytics-web-srv`'s
config. See [Admin Functions
Reference](functions-reference.md#list_audience_grants) for the full schema.

### Caching and outages

A snapshot is served for `MICROMEGAS_AUTH_CACHE_TTL_SECONDS` (default 60).
Revocation is therefore not instant: a `DELETE` removes the row at once, but
each flight-sql process keeps granting the removed access until its next
refresh.

Outage behavior differs from the DB-backed key store's. Once a process has
loaded the table successfully, later refresh failures keep serving the last good
snapshot indefinitely. A fresh process whose first query hits a down DB has no
snapshot and fails closed, retrying at most once per TTL window. A sustained
outage surfaces on `audience_grant_refresh_error_count`, not on the request
path.
