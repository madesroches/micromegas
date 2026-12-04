# Dependabot Alerts Batch (Dec 2026) Plan

## Overview
Clear the 21 open Dependabot alerts (alert 730 to alert 750). All are npm lockfile entries for five packages (`cross-spawn`, `dompurify`, `websocket-driver`, `ws`, `terser`) across five JavaScript projects. Patched versions already satisfy the declared ranges only for `cross-spawn` and `terser`; `dompurify`, `ws` and `websocket-driver` need their `resolutions` / `overrides` floors raised. The fix is a lockfile refresh plus those floor bumps; no source change.

## Current State (alerts as of 2026-12-04)

No Rust or Python alerts are open.

| Package | Locked | Alerts | Severity | Patched in | Declared by |
|---|---|---|---|---|---|
| `cross-spawn` | 7.0.6 | 730, 734, 735 (critical); 745, 748, 750 (high) | critical | 7.1.0 | `execa`, `webpack-cli`, eslint and friends: `^7.0.x` |
| `dompurify` | 3.4.17 | 732, 733, 744 (medium); 746, 747, 749 (high) | high | 3.5.0 | root and `doc/*` `resolutions` / deps: `^3.4.17` |
| `websocket-driver` | 0.7.5 | 737-739, 741-743 | critical | 0.8.2 | root `resolutions`: `^0.7.5` (overrides `faye-websocket`'s `>=0.5.1`, reached via `tiny-lr`) |
| `ws` | 8.21.0 | 731, 736 | high | 8.23.0 | root and `analytics-web-app` `resolutions`: `^8.21.0` |
| `terser` | 5.44.1 | 740 | medium | 5.51.3 | `terser-webpack-plugin@5.3.16`: `^5.31.1` |

Affected lockfiles:
- `yarn.lock` (root): all five packages
- `analytics-web-app/yarn.lock`: `cross-spawn`, `ws`
- `welcome/yarn.lock`: `cross-spawn`
- `doc/intro-micromegas/yarn.lock`: `dompurify`
- `doc/high-frequency-observability/package-lock.json` (npm, not yarn): `dompurify`, not a direct dependency; it comes via `mermaid` and is constrained by the npm `overrides` entry `^3.4.17`

`doc/notebooks` and `doc/unified-observability-for-games` have no affected packages.

Several alerts name different patched versions for the same package (for example `websocket-driver` 0.8.0, 0.8.1, 0.8.2). The highest one, 0.8.2, clears them all. Latest releases at the time of writing: `dompurify` 3.5.1, `websocket-driver` 0.8.3, `terser` 5.51.4, `ws` 8.23.1, `cross-spawn` 7.x line (8.0.0 is a major bump and stays out of range).

Precedent: `tasks/completed/dependabot_alerts_batch_apr_2026_plan.md`, and commit 9ea304051 (tar / minimatch / glob / react-router), which refreshed the same set of lockfiles.

## Design

The packages are resolved by yarn berry (lockfile `__metadata.version: 9`) and npm, and the existing locked versions are simply older than the newest in-range release. Re-resolve only the affected packages so the diff stays minimal:

- Yarn projects: `yarn up -R <pkg>` (recursive upgrade within the declared ranges). Run in the root, `analytics-web-app`, `welcome` and `doc/intro-micromegas`, naming only the packages each lockfile contains.
- `doc/high-frequency-observability`: bump the `dompurify` `overrides` entry to `^3.5.0` in `package.json` (the `^3.4.17` floor sits inside the vulnerable range), then `npm update dompurify`.

Floor bumps (project precedent, e.g. commit 9ea304051 for minimatch): `dompurify` to `^3.5.0` in root and `doc/intro-micromegas` `resolutions`; `ws` to `^8.23.0` in root and `analytics-web-app` `resolutions`. Do each before the respective `yarn up -R`.

`websocket-driver` is the only 0.x minor jump (0.7 to 0.8), and the root `package.json` `resolutions` entry `"websocket-driver": "^0.7.5"` blocks it, so `yarn up -R websocket-driver` cannot reach the fix. Bump that entry to `"websocket-driver": "^0.8.2"` before the root `yarn up -R`.

## Implementation Steps
1. Work on `dependabot-alerts-dec-2026` (branched from the plan's branch).
2. Root: bump the `resolutions` in `package.json` (`websocket-driver` to `^0.8.2`, `dompurify` to `^3.5.0`, `ws` to `^8.23.0`), then run `yarn up -R cross-spawn dompurify websocket-driver ws terser`.
3. `analytics-web-app`: bump the `ws` resolution to `^8.23.0` in `package.json`, then `yarn up -R cross-spawn ws`.
4. `welcome`: `yarn up -R cross-spawn`.
5. `doc/intro-micromegas`: bump the `dompurify` resolution to `^3.5.0` in `package.json`, then `yarn up -R dompurify`.
6. `doc/high-frequency-observability`: bump the `dompurify` `overrides` entry to `^3.5.0` in `package.json`, then `npm update dompurify`.
7. Confirm with `git diff --stat` that only lockfiles and the `package.json` floor bumps (root, `analytics-web-app`, `doc/intro-micromegas`, `doc/high-frequency-observability`) changed, and grep each lockfile for the packages to confirm the versions in the table above or later (including no leftover second entry at an old version).
8. Add a `CHANGELOG.md` entry under Unreleased, in the style of the tar / minimatch entry: `**Security:** Bump ... in the JavaScript lockfiles ..., clearing the open Dependabot alerts for them. No SQL changes.` Mention the floor bumps: `websocket-driver` `^0.7.5` to `^0.8.2`, `dompurify` to `^3.5.0`, `ws` to `^8.23.0`.
9. Commit locally; push or open a PR only on explicit instruction.

## Files to Modify
- `package.json` (root `websocket-driver`, `dompurify` and `ws` resolutions)
- `analytics-web-app/package.json` (`ws` resolution)
- `doc/intro-micromegas/package.json` (`dompurify` resolution)
- `doc/high-frequency-observability/package.json` (`dompurify` override)
- `yarn.lock`
- `analytics-web-app/yarn.lock`
- `welcome/yarn.lock`
- `doc/intro-micromegas/yarn.lock`
- `doc/high-frequency-observability/package-lock.json`
- `CHANGELOG.md`

## Documentation
`CHANGELOG.md` only. No `mkdocs/` change.

## Testing Strategy
No new automated tests: no behavior changes, only dependency versions.
- `yarn install --immutable` in each yarn project, and `npm ci` in `doc/high-frequency-observability`, to confirm the lockfiles are consistent.
- `analytics-web-app`: `yarn type-check`, `yarn lint`, `yarn test` (it uses `ws` and `cross-spawn` through its tooling).
- `welcome`: `yarn build` (its tooling uses `cross-spawn`).
- `doc/intro-micromegas` and `doc/high-frequency-observability`: their build commands (`yarn build` / `npm run build`), since `dompurify` is exercised at build time through `mermaid`.
- Root: `yarn workspace micromegas-micromegas-datasource build`, run from the root, for `terser` only (the production build never loads `websocket-driver`).
- Root: `yarn workspace micromegas-micromegas-datasource dev` as a smoke check for the `websocket-driver` bump: `webpack-livereload-plugin` -> `tiny-lr` -> `faye-websocket` -> `websocket-driver` is loaded only in development mode (`grafana/.config/webpack/webpack.config.ts:189`). Confirm the livereload server starts (port 35729) without errors.
- After merge, confirm GitHub re-scans and the alerts close. Do not dismiss any alert that stays open.

## Open Questions
None.
