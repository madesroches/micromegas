# Server-Side Deployment Notes Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1832

## Overview

Move deployment-wide query guidance (environment conventions, which subset view to prefer over
`log_entries`, row counts and stricter windows for the largest views) from the per-user
`~/.micromegas/query-notes.md` file to the server. A new `deployment_notes` setting holds a
markdown document edited on the admin Settings page, a new `deployment_notes()` table function
serves it to every caller, and the `micromegas-query` skill reads it together with the view set
names in its first query. Everyone querying a deployment then sees the same notes, with no
out-of-band distribution.

## Current State

- **Settings registry** — `rust/public/src/settings.rs`. `SettingKind` (`Bool`, `Count`,
  `NameList`, `Days`, `TagHorizons`, `DataFusionConfig`) drives validation in
  `SettingSpec::validate`; `SETTINGS` lists the registered keys; `DbOverrides::from_rows` parses
  each stored row into a typed field (an unhandled registered key hits the
  `other => bail!(...)` arm); `DbOverrides::stored_keys` lists keys that have a row;
  `SettingsSource` resolves DB row → env var → default through the `SnapshotSource` TTL cache
  (`MICROMEGAS_AUTH_CACHE_TTL_SECONDS`).
- **Settings REST surface** — `rust/analytics-web-srv/src/settings.rs` serves
  `GET /api/settings` and `PUT`/`DELETE /api/settings/{key}` generically from `SETTINGS`
  (`kind: spec.kind.as_str()`), admin-gated, with `updated_by` and the control-plane audit log.
  No kind-specific code there.
- **Settings page** — `analytics-web-app/src/routes/SettingsPage.tsx` (`ValueView` per kind,
  `EditDialog` with one input per kind, `GROUPS` by key prefix) and
  `analytics-web-app/src/lib/settings-api.ts` (`SettingKind`, `SettingValue` unions).
- **flight-sql session** — `FlightSqlServiceImpl` (`rust/public/src/servers/flight_sql_service_impl.rs`)
  already holds `settings: Arc<SettingsSource>`. It builds the per-query `SessionContext` with
  `make_session_context` in two places: the `do_get` execute path (~line 950) and the
  prepared-statement path (~line 1696). Lakehouse UDTFs are registered in
  `register_lakehouse_functions` (`rust/analytics/src/lakehouse/query.rs`), in the `analytics`
  crate, which cannot see `SettingsSource` (it lives in the `micromegas` crate above it).
- **UDTF precedent** — `list_view_sets_table_function.rs` / `list_audience_grants_table_function.rs`:
  a `TableFunctionImpl` returning a lazy `TableProvider` whose async `scan` builds a
  `MemorySourceConfig`.
- **Skill** — `rust/public/src/servers/mcp/skills/micromegas-query/SKILL.md` (canonical, served
  over MCP) and its copy `claude-plugin/skills/micromegas-query/SKILL.md` (synced by
  `build/sync_claude_plugin_skills.py`; a Rust test fails when they differ; bump
  `claude-plugin/.claude-plugin/plugin.json` `version` on change). Its `## Deployment notes`
  section reads `~/.micromegas/query-notes.md` and lets it only tighten a `description`; the
  first step of `## Available views` is `SELECT view_set_name FROM list_view_sets() LIMIT 100`.

## Design

### Setting

In `rust/public/src/settings.rs`:

- `pub const DEPLOYMENT_NOTES: &str = "deployment_notes";`
- `SettingKind::Markdown` — "JSON string holding a markdown document", `as_str() == "markdown"`.
  `validate` accepts any JSON string and rejects everything else.
- `SETTINGS` entry: `env_var: None`, `kind: Markdown`, `default: "\"\""`, description along the
  lines of "Markdown notes about this deployment for everyone querying it (environment
  conventions, preferred views, row counts, stricter time windows). Served by
  `deployment_notes()` and read by the micromegas-query skill."
- `DbOverrides.deployment_notes: Option<Arc<str>>`, filled in `from_rows`, listed in
  `stored_keys`.
- `SettingsSource::deployment_notes(&self) -> Result<Option<Arc<str>>>` — the stored value, or
  `None` when unset **or** when the stored value is blank (whitespace only), so a saved empty
  editor behaves like no notes. No env tier.

### `deployment_notes()` table function

New file `rust/public/src/servers/deployment_notes_table_function.rs` (in the `micromegas`
crate, next to its only caller):

- `DeploymentNotesTableFunction { settings: Arc<SettingsSource> }` implementing
  `TableFunctionImpl`; a non-empty argument list returns
  `plan_err!("deployment_notes() takes no arguments")`.
- Its provider's schema: one column `body: Utf8`, non-nullable.
- `scan` awaits `settings.deployment_notes()`; `Some(text)` → one row, `None` → zero rows. A
  settings load error is returned as a `DataFusionError::External` (the query fails; it never
  pretends there are no notes).
- `pub fn register_deployment_notes(ctx: &SessionContext, settings: Arc<SettingsSource>)` —
  called by `FlightSqlServiceImpl` right after both `make_session_context` calls, so execution
  and prepared-statement planning see the same function. Registered for every caller, not
  admin-gated (the notes are meant for everyone who can query).

### Admin page

- `settings-api.ts`: add `'markdown'` to `SettingKind` and `string` to `SettingValue`.
- `SettingsPage.tsx`:
  - `GROUPS`: add `{ prefix: 'deployment_', title: 'Query guidance' }`.
  - `ValueView` for `markdown`: "empty" (muted) when blank, otherwise the first few lines in a
    `whitespace-pre-wrap` monospace block clamped to a small height (raw text, no markdown
    rendering).
  - `EditDialog`: a `markdownText` state and a monospace `<textarea>` (~16 rows) for the
    `markdown` kind; the dialog widens (`max-w-3xl` instead of `max-w-md`) for this kind only.
    Always valid input. `pendingValue()` (~:195-203) needs an explicit
    `if (entry.kind === 'markdown') return markdownText` branch ahead of the name-list
    fall-through (which would return `names`), and the `useEffect` initializer (~:157-183) needs
    `setMarkdownText(entry.kind === 'markdown' ? (current as string) : '')`.

### Skill

In the canonical `SKILL.md`:

- `## Available views` first step becomes the combined read:

  ```
  micromegas-query "SELECT 'notes' AS kind, body AS text FROM deployment_notes() UNION ALL SELECT 'view_set', view_set_name FROM list_view_sets() ORDER BY kind LIMIT 101" --begin 1h --format json
  ```

  If it fails because `deployment_notes` does not exist (older server), run the names-only
  `list_view_sets()` read instead. The second step (descriptions for selected views) is
  unchanged.
- `## Deployment notes` is rewritten: the `notes` row is operator-written guidance for this
  deployment with the **same authority as view descriptions** (binding, like rule 7), not the
  "can only tighten" rule. `~/.micromegas/query-notes.md` stays as an optional **personal**
  overlay that keeps the "can only tighten" rule; deployment-wide facts belong in the setting.
- Run `build/sync_claude_plugin_skills.py`, bump the plugin `version`.

## Implementation Steps

1. `rust/public/src/settings.rs`: `DEPLOYMENT_NOTES`, `SettingKind::Markdown`, registry entry,
   `DbOverrides` field + `from_rows` + `stored_keys`, `SettingsSource::deployment_notes`.
2. `rust/public/src/servers/deployment_notes_table_function.rs` + `pub mod` in
   `rust/public/src/servers/mod.rs`, with a `///` doc line above the `pub mod` (every module
   there has one).
3. `rust/public/src/servers/flight_sql_service_impl.rs`: call `register_deployment_notes` after
   both `make_session_context` calls. Update the `with_isolation_config` doc comment in
   `rust/public/src/servers/flight_sql_server.rs` (~:188-192): a pinned settings source also
   ignores stored `deployment_notes` (`deployment_notes()` returns no row).
4. Tests (see Testing Strategy).
5. `analytics-web-app/src/lib/settings-api.ts`, `analytics-web-app/src/routes/SettingsPage.tsx`,
   `analytics-web-app/src/routes/__tests__/SettingsPage.test.tsx`.
6. Skill edit, sync, plugin version bump.
7. Docs and changelog (see Documentation).

## Files to Modify

- `rust/public/src/settings.rs`
- `rust/public/src/servers/mod.rs`
- `rust/public/src/servers/deployment_notes_table_function.rs` (new)
- `rust/public/src/servers/flight_sql_service_impl.rs`
- `rust/public/src/servers/flight_sql_server.rs` (doc comment)
- `rust/public/tests/read_policy_threading_tests.rs`
- `rust/public/tests/settings_tests.rs`
- `rust/public/tests/deployment_notes_tests.rs` (new)
- `analytics-web-app/src/lib/settings-api.ts`
- `analytics-web-app/src/routes/SettingsPage.tsx`
- `analytics-web-app/src/routes/__tests__/SettingsPage.test.tsx`
- `rust/public/src/servers/mcp/skills/micromegas-query/SKILL.md`
- `claude-plugin/skills/micromegas-query/SKILL.md` (synced)
- `claude-plugin/.claude-plugin/plugin.json`
- `mkdocs/docs/admin/authorization.md`, `mkdocs/docs/admin/web-app.md`,
  `mkdocs/docs/admin/functions-reference.md`, `mkdocs/docs/query-guide/functions-reference.md`
- `CHANGELOG.md`

## Decisions

- Blank stored notes are treated as unset: `deployment_notes()` returns no row.
- `~/.micromegas/query-notes.md` is kept as a personal, tighten-only overlay rather than
  dropped, so existing users' files keep working while deployment facts move to the setting.
- Stored as a setting rather than a new table.
- Registered from `FlightSqlServiceImpl`, not `register_lakehouse_functions` or
  `SessionConfigurator` (which also serves materialization sessions).
- Plain textarea, no markdown editor dependency.

## Documentation

- `mkdocs/docs/admin/authorization.md` `## Settings`: add `deployment_notes` to both lists of
  no-env-var settings (~:35 "can be changed at runtime" and ~:47 "revert to no overrides"),
  wording its reset as "reverts to empty notes".
- `mkdocs/docs/admin/web-app.md` `## Settings`: add `deployment_notes` to both the key list
  (~:136-137) and the Reset sentence (~:142-143), wording its reset as "reverts to empty
  notes"; add "a multi-line text editor" to the dialog kinds.
- `mkdocs/docs/admin/functions-reference.md`: a `deployment_notes()` section (caller-scoped
  note like `list_audience_grants()`: available to every caller; one `body` column; no row when
  unset; refresh latency of one settings cache TTL).
- `mkdocs/docs/query-guide/functions-reference.md`: a `#### deployment_notes()` entry next to
  `list_view_sets()` and `list_audience_grants()`: "Available to every caller", linking to the
  admin reference's `deployment_notes()` section.
- `CHANGELOG.md` Unreleased entry.

## Testing Strategy

All no-DB unit tests:

- `rust/public/tests/settings_tests.rs`: `Markdown` validation accepts a string (including
  empty) and rejects a number / array / object; `DbOverrides::from_rows` with a
  `deployment_notes` row fills the field and lists it in `stored_keys`;
  `SettingsSource::with_overrides` → `deployment_notes()` returns `None` when unset, `None` when
  blank, `Some` with the text otherwise.
- `rust/public/tests/deployment_notes_tests.rs`: a plain `SessionContext` with
  `register_deployment_notes` over `SettingsSource::with_overrides`; `SELECT * FROM
  deployment_notes()` returns one `body` row when set and zero rows when unset; passing an argument is an error.
- `rust/public/tests/read_policy_threading_tests.rs` (reuses `start_server` with
  `SettingsSource::with_overrides`): `client.prepare("SELECT * FROM
  deployment_notes()")` succeeds; the exact SKILL.md combined query returns the `notes` row
  first, followed by the `view_set` rows.
- `SettingsPage.test.tsx`: a `markdown` entry renders the preview; editing it opens a textarea
  and `setSetting` is called with the typed string.
- Existing skill-sync test covers the SKILL.md copy.

## Manual Verification

Short smoke check: start `python3 local_test_env/ai_scripts/start_services.py --monolith`
(runs with `--disable-auth`, where `/api/settings` returns 503, so the Admin page needs OIDC
configured), set the value with a direct `INSERT INTO settings (key, value, updated_at,
updated_by) VALUES ('deployment_notes', '"hello"', now(), 'manual') ON CONFLICT (key) DO UPDATE
SET value = EXCLUDED.value`, wait one cache TTL, and run the skill's combined query.

## Open Questions

- When the server-side deployment notes and a view's `description` conflict (e.g. the notes allow
  a wider time window than the description), which wins: may the notes override a description, or
  does the stricter always win? The plan gives both the same binding authority, so the code
  cannot settle it.
