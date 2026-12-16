# Analytics Web App Deployment

> **TLDR:** The web app is a dev/demo tool. For production use, query via FlightSQL directly.

## Quick Start (Dev)

```bash
cd analytics-web-app
python start_analytics_web.py
```

Opens on `http://localhost:3000` with backend on `:8000`. Automatically sets localhost defaults.

## Environment Variables

### Required

```bash
# OIDC provider configuration (same format as FlightSQL server)
export MICROMEGAS_OIDC_CONFIG='{
  "issuers": [
    {
      "issuer": "https://accounts.google.com",
      "audience": "your-client-id.apps.googleusercontent.com"
    }
  ]
}'

# CORS and OAuth callback
export MICROMEGAS_WEB_CORS_ORIGIN="http://localhost:3000"
export MICROMEGAS_AUTH_REDIRECT_URI="http://localhost:3000/auth/callback"

# OAuth state signing secret (IMPORTANT: must be same across all instances)
# Generate with: openssl rand -base64 32
export MICROMEGAS_STATE_SECRET="your-random-secret-here"

# URL prefix (use "/" for root, "/analytics" for a sub-path)
export MICROMEGAS_BASE_PATH="/"

# PostgreSQL database for the web app (screens, data sources, maps catalog)
export MICROMEGAS_APP_SQL_CONNECTION_STRING="postgres://user:pass@localhost/analytics_web"

# Key management (Admin -> Analytics API Keys / Ingestion API Keys / Groups / Settings);
# audience grants are managed from the Audience Access page (/audiences,
# open to every authenticated user -- see "Audience Access" below), the
# micromegas-grants CLI, or list_audience_grants() from any SQL client.
# REQUIRED whenever auth is enabled -- `analytics-web-srv` bails at startup
# naming this var if it's unset, since without it no session can resolve
# admin-ness or group grants at all: admin-ness itself now comes from the
# `admins` local group (see mkdocs/docs/admin/groups.md), resolved from this
# same connection. Only reachable as unset under `--disable-auth`, where
# these routes return a fixed 503 (`AUTH_DISABLED`) regardless. Backs ALL
# FOUR route groups -- analytics-web-srv is the sole admin HTTP surface for
# ingestion_api_keys, analytics_api_keys, audience_grants, and
# groups/group_members, plus the settings table, writing directly to Postgres
# for each (see mkdocs/docs/admin/api-keys.md). Must point at a telemetry DB
# where the v12 migration has already run (via ingestion or a lakehouse-role
# monolith) -- v12 is required, not just v7, since the group store needs the
# groups/group_members tables added at v10 and the settings store needs the
# settings table added at v12 -- or the self-service routes fail with a
# retryable 503 until the migration runs.
export MICROMEGAS_SQL_CONNECTION_STRING="postgres://user:pass@localhost/telemetry"
```

### Optional

```bash
# Cookie settings (production)
export MICROMEGAS_COOKIE_DOMAIN=".example.com"
export MICROMEGAS_SECURE_COOKIES="true"  # HTTPS only

# Map assets (object store URI; see "Maps" below)
export MICROMEGAS_MAPS_OBJECT_STORE_URI="s3://my-bucket/maps/"
export MICROMEGAS_MAPS_MAX_UPLOAD_BYTES="268435456"  # 256 MiB default

# The deployment's default audience: what a mint request that supplies
# no `audience` gets, and what the ingestion edge stamps onto a credential
# with no bound audience of its own (see
# mkdocs/docs/admin/authorization.md#audience-stamping).
# Defaults to `public` when unset -- see
# mkdocs/docs/admin/api-keys.md#what-audience-does-a-key-carry.
export MICROMEGAS_DEFAULT_AUDIENCE="public"

# Env fallback for the `self_service_mint` setting (Admin -> Settings; a stored
# value wins). Self-service ingestion key mint -- off by default, admin-only
# mint until explicitly enabled. Lets a non-admin caller with a matching `mint` grant
# (or lazily claiming a brand-new audience) mint their own key, and gates
# GET .../audience-grants/my-audiences the same way -- see
# mkdocs/docs/admin/authorization.md#self-service-ingestion-key-mint.
export MICROMEGAS_SELF_SERVICE_MINT="false"

# Env fallbacks for the per-caller bound settings once `self_service_mint` is
# on -- backstops against a runaway/abusive caller, not routine-use quotas.
export MICROMEGAS_SELF_SERVICE_MAX_CLAIMS_PER_CALLER="25"
export MICROMEGAS_SELF_SERVICE_MAX_KEYS_PER_CALLER="100"

# Disable auth (dev only) -- also disables all three key/grant-management
# route groups above (a fixed 503 answers them instead), not just cookie
# auth on the rest of the API.
analytics-web-srv --disable-auth
```

## Admin hub

**Admin** (`/admin`) is open to **every authenticated user**, not just admins — `AuthGuard` on
this route carries no `requireAdmin`. It renders a role-filtered card grid: an admin sees all
eleven cards; a non-admin sees only the two that have a real non-admin capability —
**Ingestion API Keys** (mint only — see [Web app admin pages](api-keys.md#web-app-admin-pages))
and **Audience Access** (see [Audience Access](#audience-access)). The other nine — Data Sources,
Export Screens, Import Screens, Maps, Analytics API Keys, Query Deny List, View Sets, Groups, Settings — have no
non-admin capability at all and stay hidden from a non-admin, same as their pages stay gated by
`<AuthGuard requireAdmin>`.

While the `admins` local group still holds a wildcard (`*`) member (see
[Groups](groups.md)), the hub renders an unmissable warning banner — fetched only when
`user.is_admin`, which under the wildcard is everyone, so the warning reaches whoever it applies
to.

The sidebar's bottom-left "Admin" icon is shown to every authenticated user for the same reason;
following it to `/admin` never dead-ends a non-admin who has a legitimate reason to be there (an
old bookmark, a link an admin pasted, or the natural place to look for "Ingestion API Keys").

## Groups

**Admin → Groups** (`/admin/groups`) manages local group membership, including the reserved
`admins` group — see [Groups](groups.md) for the full model, the routes, and the CLI. The page
shows every group with its member count; selecting one shows its members as chips (`*`
highlighted, `group:` chips linking to the nested group) with a remove control and an **Add
member** dialog whose kind toggle (everyone / user / group / key) mirrors the Audience Access
page's own grant dialog. The `key` kind (hidden for `admins`) picks a live analytics API key from
a list; a `key:` chip shows the key's name, with its id as a tooltip, and a "revoked" tag once the
key is revoked.

## Settings

**Admin → Settings** (`/admin/settings`) edits the deployment-wide [settings](authorization.md#settings)
stored in the database: `public_view_sets`, the four `self_service_*` settings, `retention_days`,
`retention_by_stream_tag`, `datafusion_config_query`, `datafusion_config_maintenance`, `parquet_row_group_flush_mb` and `deployment_notes`. Rows are grouped by key prefix, each showing the stored value, a source
pill (**Database** for a stored value, **Env / default** otherwise, or **Default** for a setting with
no environment variable), and who last changed it. **Edit** opens a dialog that fits the setting (a
toggle, a number, a list of names, a tag-to-retention row editor, an option-to-value row editor, or a multi-line text editor); **Reset** deletes the stored
value so the key reverts to its environment variable or default (`retention_by_stream_tag`, `datafusion_config_query` and
`datafusion_config_maintenance` have no environment variable, so they revert to no overrides, and `deployment_notes` reverts to empty notes). A change reaches every replica within one cache
refresh, not immediately. The page cannot see each service's environment, so it shows the variable
name (only for settings that have one) and the built-in default rather than an effective value. Every change is recorded in the
[control-plane audit log](control-plane-audit-log.md). Like the other admin pages it is unavailable
under `--disable-auth`.

## Maps

Map cells render GLB assets fetched from a server-side object store. Set `MICROMEGAS_MAPS_OBJECT_STORE_URI` to a prefix the web-app process can read **and write** — admins upload and delete GLBs through **Admin → Maps**, which calls `PUT`/`DELETE` on `/api/maps/blob/{filename}`. If the variable is unset, the maps endpoints return 503 and the dropdown is empty.

**IAM / credentials.** The process credentials need read, write, delete and list on the configured prefix (see [required permissions](object-storage.md#required-permissions)). Read-only credentials are sufficient only if you keep populating maps out-of-band (`aws s3 cp ...`) and don't expose the admin page.

**Upload cap.** `MICROMEGAS_MAPS_MAX_UPLOAD_BYTES` bounds the per-request body for uploads (default 256 MiB). The cap is enforced before the body is buffered. The handler gzips on upload and the read path serves bytes verbatim with `Content-Encoding: gzip`. Bare uploads (no metadata) are served uncompressed.

**Catalog discovery.** The catalog is derived at request time by listing every `*.glb` object directly under the configured prefix — there is no `maps.json` to keep in sync. Display names are derived client-side: the `.glb` extension is stripped (`Arena_North.glb` → `Arena_North`).

**Out-of-band uploads.** Ops can drop `.glb` files directly into the configured prefix (no UI required), but the upload must set `Content-Type: model/gltf-binary` and `Content-Encoding: gzip` if pre-compressed. The Admin → Maps page is the recommended path because it handles the compression and metadata in one shot.

**GLB authoring contract.** The renderer expects each GLB to satisfy these invariants — there is no fallback path:

- **Z-up** — the only hard axis constraint; the renderer pins `scene.up = (0, 0, 1)` and has no axis-conversion step. Handedness and units must simply match between the GLB and the event data (no specific units required, no auto-centering, no scaling).
- **Exactly one perspective camera** referenced from `scenes[0]`, used to seed the initial camera (position, orientation, fov, near, far). Camera roll is dropped when seeding the orbit controller.
- **`KHR_lights_punctual`** — directional lights live inside the scene tree and render automatically.
- **`MM_ambient_light`** vendor extension — `{ color: [r, g, b], intensity: number }` at the root extensions; the renderer reads it directly from `gltf.parser.json.extensions`.

GLBs missing the camera log a console error and fall back to the default seed framing (likely mis-framed); GLBs missing `MM_ambient_light` log a console error and render without ambient illumination. These are visible failure modes that signal a non-conforming GLB.

> Because the contract uses Z-up, the GLBs are technically out of spec for glTF 2.0 (which mandates Y-up). External viewers — Blender, online glTF validators, Windows 3D Viewer — will render them rotated. The micromegas web-app is the only intended consumer.

**URI grammar.** Same shape as `MICROMEGAS_OBJECT_STORE_URI` (see [Object Storage](object-storage.md); passed through `object_store::parse_url_opts`):

| Backend | Example |
|---|---|
| Local dev | `file:///home/you/lake/maps/` |
| AWS prod | `s3://my-bucket/maps/` |
| GCS | `gs://my-bucket/maps/` |
| Azure | `az://my-container/maps/` |

`start_analytics_web.py` defaults this to `<MICROMEGAS_OBJECT_STORE_URI>/maps/` — i.e. a `maps/` sibling of the telemetry lake — so a single lake root supplies both telemetry blobs and map assets for local dev.

## Query Deny List

**Admin → Query Deny List** (`/admin/query-deny-list`) is a front end for the three SQL functions
described in [Admin Functions → Query Deny List](functions-reference.md#query-deny-list) —
`list_query_denials()`, `deny_queries(match_expr, reason)`, `remove_query_denial(rule_id)` —
issued through `POST /api/admin/query-stream` (see [Admin mode](#admin-mode)), against
whichever data source the admin has selected. There is no
dedicated REST route and no second copy of the rule store: the screen manages the deny list of
the deployment it's pointed at.

The screen shows a table of rules (match expression, reason, creator, created time, and a
relative "last hit" — "4 s ago" reads as "still firing", "3 weeks ago" as "probably safe to
remove") plus a **Deny a Query** dialog: an expression textarea, insert-chips for the common
predicates, a link to the match-context reference, and a required reason field. A compile error
from the server (e.g. a non-boolean expression, or one with no column reference) is shown inline
against the expression, not as a page-level banner.

Like every admin route, this one is gated by `AuthGuard requireAdmin` client-side and by
`flight-sql-srv`'s own admin check server-side — the client-side guard is UX only; a non-admin
who hand-typed the SQL would get "function not found" regardless.

Because the page uses the admin endpoint, a rule's expression may mention any function name,
for example `deny_queries('sql LIKE ''%retire_partitions%''', '...')`. A deny rule that targets
`client = 'web'` does not cover queries sent in admin mode, which report client `web-admin`.

## View Sets

**Admin → View Sets** (`/admin/view-sets`) lists every view set and manages the SQL-defined ones
without hand-writing DDL. It is a front end for `list_view_set_definitions()`, `list_view_sets()`,
`list_partitions()`, `check_view_merge(ddl)` and the `CREATE [OR REPLACE]` / `DROP MATERIALIZED
VIEW` statements described in [Materialized Views](materialized-views.md), issued through
`POST /api/admin/query-stream` (see [Admin mode](#admin-mode)) against the selected data source.
There is no dedicated REST route.

The left column holds the data source selector and a table of view sets with a `ddl` or `builtin`
badge and a health label: `ok`, `read-only` for built-ins, or `failed to load` for a SQL-defined
view set whose stored definition is not loaded. Health reads `unknown` when the loaded view sets
cannot be listed. Health reflects the replica that answered the
query. Other replicas reload definitions every `MICROMEGAS_VIEW_DEFINITION_REFRESH_SECONDS`
(default 60 seconds), so right after a create or an edit the label can read `failed to load` for
up to that long.

Selecting a view set shows three tabs:

- **Definition**: the stored `CREATE` statement, read-only, with **Edit** and **Drop**. When the
  merge does not stream (a `SortExec` survives in the merge plan), a warning shows the plan line.
  **Edit** switches to an editor; **Check** plans the merge without storing anything, and **Save**
  sends the text as `CREATE OR REPLACE MATERIALIZED VIEW` after a confirmation. The name cannot be
  changed; a rename is a create followed by a drop.
- **Schema**: the column table, the sort order and the usage guide.
- **Partitions**: partition count, rows, file size and insert-time range, loaded when the tab
  opens.

**Create View Set** opens an editor pre-filled with a skeleton statement. It sends a plain
`CREATE`, so a name that already exists is refused rather than replaced. Parse errors, invalid
queries and dependent views are reported by the server and shown above the editor with the text
intact.

Saving a definition that changes the output schema invalidates the old partitions. Saving one that
keeps the schema does not rebuild anything: the existing partitions must be retired and rebuilt by
other means (see [What a redefinition means](materialized-views.md#what-a-redefinition-means)).
**Drop** retires the view set's partitions and is refused while another definition reads it. The
page does not retire or rebuild partitions itself.

## Admin mode

The web server has two query endpoints. `POST /api/query-stream` runs queries with the viewing
user's token but refuses every statement that modifies the lakehouse: view DDL (`CREATE [OR
REPLACE] / DROP MATERIALIZED VIEW`, including text that looks like DDL but does not parse) and the
functions `retire_partitions`, `retire_partition_by_metadata`, `retire_partition_by_file`,
`materialize_partitions`, `regenerate_partitions`, `deny_queries` and `remove_query_denial`. The
check runs on the SQL after notebook variables are substituted and matches the function names as
case-insensitive text, so it also refuses a query that only mentions one of them in a string
literal or a comment. Read-only admin functions (`list_query_denials`, `list_view_set_definitions`,
`check_view_merge`) are not affected. `POST /api/admin/query-stream` accepts the same requests
without that check and is restricted to admins.

The page decides which endpoint it uses, never the content of a notebook:

- **Admin pages** (`/admin/*` pages that are admin-only) always use the admin endpoint.
- **Notebooks** use the standard endpoint. An admin can choose **Enable admin mode** in the user
  menu to send that notebook's queries to the admin endpoint for the current page visit. The mode
  is never saved, and a reload, navigating away or discarding the draft turns it off. Other screen
  types never get admin mode.

While admin mode is on, nothing runs by itself: auto-refresh is paused, and time range changes,
selections, variable changes, sorting and editing a cell do not re-run anything. Only a cell's
Run, Run from here and the header Refresh button execute. Turning the mode on does not re-run
cells.

The page chrome changes to make this visible: a hatched red stripe above the header, a red frame
around the page, and an `ADMIN` pill (`ADMIN MODE`, with a **Turn off** button, in a notebook).

Queries sent through the admin endpoint report client type `web-admin` instead of `web` in the
[query audit log](../query-guide/query-audit-log.md). With `--disable-auth` everyone is an admin,
so the admin endpoint is open to everyone, but `/api/query-stream` still refuses these statements.

## Audience Access

**Audience Access** (`/audiences`) is open to **every authenticated user**, not just admins —
`AuthGuard` on this route carries no `requireAdmin`. It answers "what can I read, and why?",
lets a user share what they can already see with other users and groups, remove their own
access, revoke a share they created, and mint an ingestion key into an audience they may mint
into. Admins see the whole store and keep every power they have today (any selector including
`*`; delete any row); a non-admin sees a scoped, fewer-controls version of the same page.

A grant on the `*` audience (every audience, read axis only) shows as a card labeled
**All audiences**, listed first, with a note that it applies to audiences created later. The Add
dialog accepts `*` as the audience on the read axis (admin only), rejects it on mint, hides the
`everyone` selector for it, and shows an inline error for an audience outside
`[A-Za-z0-9_-]` instead of silently disabling **Add grant**.

Reachable from a new **Audience access** item in the header user menu (everyone) and from an
**Audience Access** card on the [Admin hub](#admin-hub) page (also every authenticated user).

**Reads go through SQL for auditing, REST for the page itself.** The page's own list calls the
small, unpaginated `GET {base_path}/api/audience-grants/visible` route (below) against this
deployment's own store — not `list_audience_grants()` and a data source, since this page's
writes are fixed to one store and its read has to be too. The caller-scoped
`list_audience_grants()` SQL table function (see
[Admin Functions Reference](functions-reference.md#list_audience_grants)) is how
`micromegas-query` and other SQL clients audit the store ad hoc; it is registered for every
authenticated caller, never admin-gated, and applies the same held-pair visibility rule
`/visible` does for a non-admin — except that it cannot see (and so cannot apply)
`analytics-web-srv`'s self-service knob the way `/visible` does, and so is always as wide open
for a non-admin as the knob-on case. See
[Self-service ingestion key mint](authorization.md#self-service-ingestion-key-mint)
for the knob and [the grant store](authorization.md#the-grant-store)
for the write policy the page's Share/Remove/Revoke controls drive.

**Unavailable under `--disable-auth`.** The page's `/visible` and `/my-audiences` reads (and
every write) 503 with `AUTH_DISABLED` in that mode, same as the admin key-management pages (see
[`api-keys.md`](api-keys.md#web-app-admin-pages)); the page detects this and renders a single
explanatory panel instead of the normal list, with no Add grant / Share / Mint / delete controls.

**What a non-admin sees and may do**, once the `self_service_mint` setting (env fallback `MICROMEGAS_SELF_SERVICE_MINT`) is on:

- **See** every grant on each `(audience, axis)` pair they hold a matching grant on — including
  other principals' rows on that same pair, which is what lets them answer "who else can see
  this."
- **Share** a pair they hold, with a `user:<id>`, `group:<id>`, or (on the `read` axis)
  `key:<key_id>` selector only — never `*`, and never a pair held only through a `*` row (the page
  never offers a control that would always fail server-side). A non-admin can't list API keys, so
  the `key` kind is a text field for the key id the key's operator gives them; admins get a list
  of live keys. `key:` chips show the key's name and a "revoked" tag once it is revoked.
- **Remove their own** direct `user:<their email>` row, or **revoke** any row they themselves
  created.
- **Mint** an ingestion key into an existing mintable audience, or claim a brand-new one — the
  same self-service mint the CLI (`micromegas-setup-telemetry`) already exposes, now with a
  browser dialog.

**`public` ships with seeded Read and Mint rows, visible on this page like any other grant.**
Schema v9 seeds `('public', 'read', '*')` and `('public', 'mint', '*')` — an admin sees both under
`public`'s Read and Mint columns, attributed to `default` rather than a colleague's identity;
`public` is not a special case with an empty Mint column, it is two ordinary rows. A non-admin
who holds no other grant on that `(audience, axis)` pair sees only the rows' *effect* — `public`
shows up in the audiences they can read and mint — because the held-pair rule strips `*` from the
caller's own bound selectors, not from the rows returned; a non-admin who does hold another grant
on the same pair (e.g. an admin-created `('public', 'read', 'user:<id>')` row) sees the seeded
row too, same as any other row on a pair they hold. To open a *custom* deployment default
(`MICROMEGAS_DEFAULT_AUDIENCE` set to
something other than `public`) the same way, an admin uses the **Add grant** dialog with Axis =
Mint and Selector = **Everyone** on that audience — the same recipe the seeded `public` row is an
instance of.

With the knob off, the page still renders — it shows only the caller's own rows and disables
Share/Remove/Revoke/Mint, with a note explaining why.

**`AuthGuard` is UX only, here as everywhere else.** The route itself carries no server-side
gate beyond ordinary authentication; every actual authorization decision (the held-pair
visibility rule, the per-pair hold check on create, the own-row/created-by check on delete, the
self-service knob) is enforced server-side, in SQL or in the REST handlers, regardless of what
the client renders.

## Production Notes

**CORS Origin must match OAuth redirect URI origin:**
```bash
MICROMEGAS_WEB_CORS_ORIGIN="https://analytics.example.com"
MICROMEGAS_AUTH_REDIRECT_URI="https://analytics.example.com/auth/callback"
```

**Deploying behind a reverse proxy with path prefix:**
```bash
# Example: ALB routes /analytics/* to the web app
MICROMEGAS_BASE_PATH="/analytics"
MICROMEGAS_WEB_CORS_ORIGIN="https://example.com"
MICROMEGAS_AUTH_REDIRECT_URI="https://example.com/analytics/auth/callback"
```

Routes become: `/analytics/api/health`, `/analytics/api/query-stream`, `/analytics/auth/*`, etc.
The same container image works for any base path - no rebuild needed.

## API Routes

Without `MICROMEGAS_BASE_PATH` (or with `"/"`):
- `GET /api/health` — Health check (public)
- `GET /api/ready` — Readiness check (public)
- `POST /api/query-stream` — Execute SQL query (streaming NDJSON); refuses statements that modify the lakehouse
- `POST /api/admin/query-stream` — Same, admin only, accepts statements that modify the lakehouse (see [Admin mode](#admin-mode))
- `GET /api/screen-types` — List screen types
- `GET /api/screen-types/{type_name}/default` — Default config for a screen type
- `GET /api/screens`, `POST /api/screens` — List / create screens
- `GET /api/screens/{name}`, `PUT`, `DELETE` — Get / update / delete screen
- `GET /api/data-sources`, `POST /api/data-sources` — List / create data sources
- `GET /api/data-sources/{name}`, `PUT`, `DELETE` — Get / update / delete data source
- `GET /api/maps/catalog` — List map assets
- `GET /api/maps/blob/{filename}`, `PUT`, `DELETE` — Fetch / upload / delete map GLB
- `GET`/`POST /api/analytics-api-keys`, `DELETE /api/analytics-api-keys/{key_id}`, `PATCH /api/analytics-api-keys/{key_id}/allowlist` — List/mint/revoke analytics API keys and set their IP allowlist, admin-only (503 under `--disable-auth`, otherwise `MICROMEGAS_SQL_CONNECTION_STRING` is required at startup — see [API Keys](api-keys.md))
- `GET`/`POST /api/ingestion-api-keys`, `DELETE /api/ingestion-api-keys/{key_id}`, `PATCH /api/ingestion-api-keys/{key_id}/allowlist` — List/mint/revoke ingestion API keys, written directly to Postgres, and set their IP allowlist, admin-only (503 under `--disable-auth`, otherwise `MICROMEGAS_SQL_CONNECTION_STRING` is required at startup — see [API Keys](api-keys.md))
- `GET`/`POST /api/audience-grants`, `DELETE /api/audience-grants?audience=&axis=&selector=`, `GET /api/audience-grants/visible`, `GET /api/audience-grants/my-audiences` — Audience grant CRUD and the caller-scoped reads (see [Authorization](authorization.md#audiences-and-grants))
- `GET`/`POST /api/groups`, `DELETE /api/groups/{name}`, `GET`/`POST /api/groups/{name}/members`, `DELETE /api/groups/{name}/members?member=` — Group CRUD and membership management, admin-only (see [Groups](groups.md))
- `GET /api/settings`, `PUT`/`DELETE /api/settings/{key}` — List, set and reset deployment settings, admin-only (see [Settings](authorization.md#settings))
- `GET /.well-known/oauth-protected-resource` — OAuth protected-resource metadata for the MCP route (public, only when MCP is enabled, see [MCP Server](mcp.md#client-configuration))
- `GET /auth/login` — Initiate OAuth login
- `GET /auth/callback` — OAuth callback
- `POST /auth/refresh` — Refresh tokens
- `POST /auth/logout` — Logout
- `GET /auth/me` — Current user info

With `MICROMEGAS_BASE_PATH="/analytics"`, all routes are prefixed (e.g., `/analytics/api/health`).

**Configure OAuth redirect in your identity provider:**
- Add the redirect URI to allowed callbacks
- For Google: Cloud Console → APIs & Services → Credentials

## MCP route

Set `MICROMEGAS_MCP_ENABLED=true` to serve an MCP endpoint at `{base_path}/mcp` for agents without a shell. See [MCP Server](mcp.md).

## Architecture

- **Frontend**: Vite/React SPA on port 3000 (dev) or served by backend (prod)
- **Backend**: Rust (`analytics-web-srv`) on port 3000 (default); the dev start script uses 8000 to avoid conflicting with the Vite dev server
- **Auth**: OIDC (ID tokens via httpOnly cookies); the optional `/mcp` route instead validates a bearer token (OIDC or analytics key), see [MCP Server](mcp.md)
- **Data**: FlightSQL queries to analytics service

Backend proxies FlightSQL with user's ID token. No direct data access.

## Command Line Options

```bash
analytics-web-srv [OPTIONS]

Options:
      --web-listen-addr <ADDR>   Listen address [default: 0.0.0.0:3000]
      --frontend-dir <DIR>       Frontend build directory [default: ../analytics-web-app/dist]
      --disable-auth             Disable authentication (dev only)
  -h, --help                     Print help
```

Example:
```bash
analytics-web-srv --web-listen-addr 0.0.0.0:8000 --frontend-dir ./dist --disable-auth
```

The listen address can also be set with `MICROMEGAS_WEB_LISTEN_ADDR`. The deprecated `--port` / `MICROMEGAS_PORT` still works on its own (bound to `0.0.0.0`) and logs a warning; setting it together with `--web-listen-addr` is a startup error. See [Listen addresses](service-lifecycle.md#listen-addresses).

**Warning:** `--disable-auth` removes authentication middleware. Do not use in production.
