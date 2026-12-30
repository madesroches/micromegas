# Dependabot Alerts 60-Open Batch Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1879

## Overview
Clear all 60 open Dependabot alerts (issue #1879). They collapse to 11 packages across three
ecosystems: seven npm packages pinned in the root / `welcome` / `analytics-web-app` / `doc/*`
lockfiles, `pyarrow` in the Python client, and three indirect Go modules in `grafana/go.mod`.
Every advisory has a published patched version, so the fix is version bumps only — floor raises on
existing `resolutions` / `overrides` entries, three new root resolutions, one Python constraint
bump and a `go get`. No source change.

## Current State (60 open alerts, 2026-12-30)

| Package | Ecosystem | Locked | Patched floor | Alerts | Declared by |
|---|---|---|---|---|---|
| `tar` | npm | 8.1.1 | **8.2.1** | 42 across 7 GHSAs | `resolutions` in all six yarn projects: `^8.0.0` |
| `minimatch` | npm | 11.0.10 | **11.0.25** | 826, 820, 800 | `resolutions`: root `^11.0.8`, welcome `^11.0.8`, analytics-web-app `^11.0.8` |
| `postcss-selector-parser` | npm | 7.1.6 | **7.1.8** | 773, 772, 771 | `resolutions`: root `^7.1.3`, welcome `^7.1.6`, analytics-web-app `^7.1.6`; also an analytics-web-app devDependency `^7.1.6` |
| `es-toolkit` | npm | 1.46.1 | **1.53.1** | 770, 769 | nothing — transitive via `mermaid` (`^1.45.1`) in `doc/intro-micromegas` (yarn) and `doc/high-frequency-observability` (npm, `package-lock.json`) |
| `parse5` | npm | 7.3.0 | **8.1.1** | 768 | nothing — transitive in root `yarn.lock` via `jsdom@^26.1.0` (jest-environment-jsdom) and `@types/jsdom@^21.1.7`, both from the `grafana` workspace's jest |
| `papaparse` | npm | 5.5.3 | **5.7.1** | 766 | nothing — pinned exactly (`npm:5.5.3`) by `@grafana/data@12.4.6` (grafana workspace dep) |
| `ua-parser-js` | npm | 1.0.41 | **1.0.42** | 824 | nothing — pinned exactly (`npm:1.0.41`) by `@grafana/faro-web-sdk@2.8.2` (via `@grafana/runtime`/`@grafana/ui` 12.4.6) |
| `pyarrow` | pip | 23.0.1 | **26.0.1** | 815, 814 | `python/micromegas/pyproject.toml`: `pyarrow = "^23.0.0"` |
| `go.opentelemetry.io/otel/exporters/otlp/otlptrace` | go | v1.46.0 | **v1.48.0** | 813 | `grafana/go.mod` indirect (grafana-plugin-sdk-go) |
| `go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracegrpc` | go | v1.46.0 | **v1.48.0** | 795, 794, 793 | `grafana/go.mod` indirect |
| `github.com/andybalholm/brotli` | go | v1.2.0 | **v1.2.7** | 792 | `grafana/go.mod` indirect |

Alert numbers by group:
- `tar` 8.1.1 — high: 774-779 (GHSA-q6pp-gp3x-fc7h), 780-785 (GHSA-qxp6-2fh7-hvwj); medium:
  786-791 (GHSA-4fq2-59rh-c7cw), 797/802/806/810/817/822 (GHSA-5vw7-xqq4-x9hg); low:
  796/801/805/809/816/821 (GHSA-9pfw-68pj-348w), 798/803/807/811/818/823 (GHSA-2h56-6pjq-xv8m),
  799/804/808/812/819/825 (GHSA-q375-c72j-q2hj). Each GHSA is one alert per sha-256 yarn.lock
  (`yarn.lock`, `welcome/`, `analytics-web-app/`, `doc/intro-micromegas/`, `doc/notebooks/`,
  `doc/unified-observability-for-games/`).

Not in this batch: 767 (`parse5` in `analytics-web-app/yarn.lock`) is auto-dismissed and stays
untouched — that project's `jsdom` 26 / `parse5` 7.3.0 pair is left as is.

Latest releases at the time of writing, for reference: `tar` 8.2.3, `minimatch` 11.0.25+,
`postcss-selector-parser` 7.1.8, `es-toolkit` 1.54.0, `parse5` 8.1.1, `papaparse` 5.7.1,
`ua-parser-js` 1.0.42, `pyarrow` 27.0.0, `otel` v1.48.0, `brotli` v1.3.0. Floors are set to the
patched versions the alerts name, per the precedent of
`tasks/completed/dependabot_alerts_dec_2026_plan.md`; the resolver picks the newest in-range.

## Design

**npm floors and new resolutions.** Every yarn project in this repo already carries the transitive
packages it does not declare directly in its own `resolutions` (or npm `overrides`) block — see
`tasks/completed/dependabot_alerts_dec_2026_plan.md`. The same three levers apply:

1. Raise the floors of the existing entries (`tar`, `minimatch`, `postcss-selector-parser`) to the
   patched versions in each manifest that declares them.
2. Add the missing entries for the three transitive-only packages that no resolution covered:
   `es-toolkit` `^1.53.1` in `doc/intro-micromegas` (`resolutions`) and
   `doc/high-frequency-observability` (`overrides`), and `papaparse` `^5.7.1`, `parse5` `^8.1.1`,
   `ua-parser-js` `^1.0.42` in the root `resolutions` block (alphabetical, as the block already is).
3. Refresh each lockfile with `yarn install` (or `npm install` in the npm-only project).

**Why `parse5`, `papaparse` and `ua-parser-js` are root resolutions rather than parent bumps.**
`@grafana/data` 12.4.6 through the latest 12.4.18 still pins `papaparse` to exactly `5.5.3`, and
`@grafana/faro-web-sdk` up to 2.16.0 still pins `ua-parser-js` to exactly `1.0.41`; `jest-environment-jsdom`
30.5.2 still depends on `jsdom ^26.1.0`, which pulls `parse5 ^7.2.1`. Overriding the leaf in the
root `resolutions` block keeps the Grafana SDK and jest where they are and touches one lockfile
entry each. `parse5` 8 is ESM-only, but Node 22.12+ and 24+ can `require()` it, and jsdom 26.1.0
only calls `parse5.parse` / `parseFragment` / `serialize` / `serializeOuter` — all still exported
by parse5 8.1.1 (verified in a scratch install: jsdom 26.1.0 on parse5 8.1.1 parses, serializes
and queries a document, and `@types/jsdom`'s only parse5 import, `Token.Location`, exists in
parse5 8). The jest and vitest suites are the real proof (see Testing Strategy).

**Python.** `pyarrow`'s caret constraint moves from `^23.0.0` to `^26.0.1` (the only 26.x release;
`^26.0.1` excludes the unpatched 26.0.0). pyarrow 26.0.1 ships cp311–cp315 wheels, covering both
CI matrix legs (3.11 and 3.14). Only `poetry lock` output changes; `micromegas` uses
`pyarrow.flight` and `pyarrow.ipc.open_stream`, both stable across 23→26.

**Go.** `go get` the three modules at their patched versions and `go mod tidy`. `otlptrace` v1.48.0
and its `go.mod` require `go 1.26.0`, which `grafana/go.mod` already declares; pulling the
exporters forward also lifts the rest of the `go.opentelemetry.io/otel` family from v1.47.0 to
v1.48.0.

## Implementation Steps
1. Work on the current `1879-clear-the-60-open-dependabot-alerts` branch.
2. Root `package.json` `resolutions`: raise `"minimatch": "^11.0.25"`, `"postcss-selector-parser": "^7.1.8"`,
   `"tar": "^8.2.1"`; add `"papaparse": "^5.7.1"`, `"parse5": "^8.1.1"`, `"ua-parser-js": "^1.0.42"`
   in alphabetical position. Run `yarn install` at the repo root.
3. `welcome/package.json` `resolutions`: `"minimatch": "^11.0.25"`, `"postcss-selector-parser": "^7.1.8"`,
   `"tar": "^8.2.1"`; then `yarn install` in `welcome/`.
4. `analytics-web-app/package.json`: the same three `resolutions` floors, plus the
   `postcss-selector-parser` devDependency floor to `^7.1.8`; then `yarn install` in
   `analytics-web-app/`.
5. `doc/intro-micromegas/package.json`: `"tar": "^8.2.1"` and a new `"es-toolkit": "^1.53.1"`
   resolution; then `yarn install` in `doc/intro-micromegas/`.
6. `doc/notebooks/package.json` and `doc/unified-observability-for-games/package.json`:
   `"tar": "^8.2.1"`; then `yarn install` in each.
7. `doc/high-frequency-observability/package.json`: add `"es-toolkit": "^1.53.1"` to `overrides`;
   then `npm install` there (it is an npm project, `package-lock.json`).
8. `python/micromegas/pyproject.toml`: `pyarrow = "^23.0.0"` → `pyarrow = "^26.0.1"`; then
   `poetry lock` in `python/micromegas/`.
9. `grafana/`:
   `go get go.opentelemetry.io/otel/exporters/otlp/otlptrace@v1.48.0 go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracegrpc@v1.48.0 github.com/andybalholm/brotli@v1.2.7`
   then `go mod tidy`.
10. Confirm the result: `git diff --stat` touches only the manifests, six yarn.lock files,
    `package-lock.json`, `poetry.lock`, `go.mod`/`go.sum` and `CHANGELOG.md`; grep each lockfile
    for each package and confirm a single entry at or above the floor (no leftover second copy at
    the old version, e.g. `tar@npm:8.1.1` gone, `parse5@npm:7.` gone, `papaparse@npm:5.5.3` gone).
11. Add one `CHANGELOG.md` entry under `## Unreleased`, in the style of the Dec 2026 security
    entries: what was bumped in the JavaScript lockfiles (naming the floor changes and the three
    new resolutions), `pyarrow` in the Python client, and the Otel exporters plus
    `andybalholm/brotli` in the Grafana plugin's Go module, ending with `No SQL changes.`
12. Commit locally. Push or open a PR only on explicit instruction.

## Files to Modify
- `package.json` (root resolutions), `yarn.lock`
- `welcome/package.json`, `welcome/yarn.lock`
- `analytics-web-app/package.json`, `analytics-web-app/yarn.lock`
- `doc/intro-micromegas/package.json`, `doc/intro-micromegas/yarn.lock`
- `doc/notebooks/package.json`, `doc/notebooks/yarn.lock`
- `doc/unified-observability-for-games/package.json`, `doc/unified-observability-for-games/yarn.lock`
- `doc/high-frequency-observability/package.json`, `doc/high-frequency-observability/package-lock.json`
- `python/micromegas/pyproject.toml`, `python/micromegas/poetry.lock`
- `grafana/go.mod`, `grafana/go.sum`
- `CHANGELOG.md`

## Trade-offs
- **`parse5` via root resolution over bumping `jsdom`.** Bumping `jsdom` to 31.3.0 would satisfy
  `parse5 ^8.1.1` naturally, but it is a major bump of the DOM jest and vitest run on, and
  `jest-environment-jsdom` 30 (the latest) still declares `jsdom ^26.1.0`, so it would need a
  resolution anyway. Forcing `parse5` alone keeps jsdom 26 and changes one leaf; jsdom 26's parse5
  call surface is fully present in parse5 8.
- **`papaparse` / `ua-parser-js` via resolution over bumping the Grafana SDK or faro.** Bumping
  `@grafana/runtime`/`@grafana/ui`/`@grafana/data` out of 12.4.6 is a plugin-wide upgrade with its
  own risk; the resolved 12.4.18 still pins `papaparse` 5.5.3, and `@grafana/faro-web-sdk` only
  needs to reach 2.17.0 before pinning 1.0.42. A leaf resolution is the narrower change.
- **`pyarrow` `^26.0.1` rather than `^27.0.0`.** The alert names 26.0.1 as patched; 27.0.0 is a
  further major with no security need. Lowest patched keeps the bump reviewable.

## Decisions
(none yet)

## Documentation
`CHANGELOG.md` only. No `mkdocs/` change.

## Testing Strategy
No new automated tests — no behavior changes, only dependency versions. The existing suites are
the regression gate for the forced leaf overrides:

- Each yarn project: `yarn install --immutable`, and `npm ci` in `doc/high-frequency-observability`,
  to prove the committed lockfiles are consistent with the manifests.
- `python3 build/grafana_ci.py`: root `yarn install`, grafana `typecheck` (checks `@types/jsdom`
  against parse5 8 types), `lint`, `test:ci` (jest on jsdom 26 + parse5 8), `build`, then Go
  `go vet`, `mage coverage` and `mage build` (the otel/brotli bump is compiled and exercised).
- `python3 build/analytics_web_ci.py`: `yarn install`, `type-check`, `lint`, `test` (vitest on
  jsdom 26 + parse5 8), `build`.
- `welcome`: `yarn lint`, `yarn build`.
- `doc/intro-micromegas`, `doc/notebooks`, `doc/unified-observability-for-games`: `yarn build`;
  `doc/high-frequency-observability`: `npm run build`. `es-toolkit` is only reached through
  `mermaid` at build time.
- `python/micromegas`: `python3 build/python_ci.py 3.12` (hermetic pytest subset plus
  `black --check`), against the relocked pyarrow.

## Manual Verification
After merge, confirm Dependabot re-scans and the alerts close — the only check that needs GitHub's
own scan; every other check is automated above:

```
gh api repos/madesroches/micromegas/dependabot/alerts --paginate \
  -q '[.[] | select(.state=="open")] | length'
```

Expected: `0` (alert 767 stays auto-dismissed, not open; #751 `rsa` is dismissed and tracked in
#1877). Do not dismiss any alert that stays open.

## Open Questions
None.
