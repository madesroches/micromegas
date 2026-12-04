# Dependabot Alerts Batch (Dec 2026) Plan

## Overview
Clear the 21 open Dependabot alerts (alert 730 to alert 750). All are npm lockfile entries for five packages (`cross-spawn`, `dompurify`, `websocket-driver`, `ws`, `terser`) across six JavaScript projects. Every patched version already satisfies the range its parent declares, so the fix is a lockfile-only refresh: no `package.json` change, no `resolutions` entry, no source change.

## Current State (alerts as of 2026-12-04)

No Rust or Python alerts are open.

| Package | Locked | Alerts | Severity | Patched in | Declared by |
|---|---|---|---|---|---|
| `cross-spawn` | 7.0.6 | 730, 734, 735 (critical); 745, 748, 750 (high) | critical | 7.1.0 | `execa`, `webpack-cli`, eslint and friends: `^7.0.x` |
| `dompurify` | 3.4.17 | 732, 733, 744 (medium); 746, 747, 749 (high) | high | 3.5.0 | root and `doc/*` `resolutions` / deps: `^3.4.17` |
| `websocket-driver` | 0.7.5 | 737 to 743 | critical | 0.8.2 | `faye-websocket@~0.10.0` (via `tiny-lr`): `>=0.5.1` |
| `ws` | 8.21.0 | 731, 736 | high | 8.23.0 | root and `analytics-web-app` direct dep: `^8.21.0` |
| `terser` | 5.44.1 | 740 | medium | 5.51.3 | `terser-webpack-plugin@5.3.16`: `^5.31.1` |

Affected lockfiles:
- `yarn.lock` (root): all five packages
- `analytics-web-app/yarn.lock`: `cross-spawn`, `ws`
- `welcome/yarn.lock`: `cross-spawn`
- `doc/intro-micromegas/yarn.lock`: `dompurify`
- `doc/high-frequency-observability/package-lock.json` (npm, not yarn): `dompurify`, a direct dependency `^3.4.17` (also pulled by `mermaid`)

`doc/notebooks` and `doc/unified-observability-for-games` have no affected packages.

Several alerts name different patched versions for the same package (for example `websocket-driver` 0.8.0, 0.8.1, 0.8.2). The highest one, 0.8.2, clears them all. Latest releases at the time of writing: `dompurify` 3.5.1, `websocket-driver` 0.8.3, `terser` 5.51.4, `ws` 8.23.1, `cross-spawn` 7.x line (8.0.0 is a major bump and stays out of range).

Precedent: `tasks/completed/dependabot_alerts_batch_apr_2026_plan.md`, and commit 9ea304051 (tar / minimatch / glob / react-router), which refreshed the same set of lockfiles.

## Design

The packages are resolved by yarn berry (lockfile `__metadata.version: 9`) and npm, and the existing locked versions are simply older than the newest in-range release. Re-resolve only the affected packages so the diff stays minimal:

- Yarn projects: `yarn up -R <pkg>` (recursive upgrade within the declared ranges). Run in the root, `analytics-web-app`, `welcome` and `doc/intro-micromegas`, naming only the packages each lockfile contains.
- `doc/high-frequency-observability`: `npm update dompurify` (lockfile only, direct dependency range `^3.4.17` already allows 3.5.x).

Only if a yarn project refuses to move a package (a parent pins an exact version) add a `resolutions` entry following the existing alphabetical convention in that `package.json`. None is expected: every declared range was checked against the patched version.

`websocket-driver` is the only 0.x minor jump (0.7 to 0.8). `faye-websocket` declares `>=0.5.1`, so yarn will take it without an override. It is only reached from `tiny-lr`, a dev-time live-reload server, so runtime exposure is nil; still, keep the bump so the alerts close.

## Implementation Steps
1. Branch from `main` (the current branch `sec` is fine if it is clean and up to date).
2. Root: `yarn up -R cross-spawn dompurify websocket-driver ws terser`.
3. `analytics-web-app`: `yarn up -R cross-spawn ws`.
4. `welcome`: `yarn up -R cross-spawn`.
5. `doc/intro-micromegas`: `yarn up -R dompurify`.
6. `doc/high-frequency-observability`: `npm update dompurify`.
7. Confirm with `git diff --stat` that only lockfiles changed, and grep each lockfile for the packages to confirm the versions in the table above or later (including no leftover second entry at an old version).
8. Add a `CHANGELOG.md` entry under Unreleased, in the style of the tar / minimatch entry: `**Security:** Bump ... in the JavaScript lockfiles ..., clearing the open Dependabot alerts for them. No SQL changes.`
9. Commit locally; push or open a PR only on explicit instruction.

## Files to Modify
- `yarn.lock`
- `analytics-web-app/yarn.lock`
- `welcome/yarn.lock`
- `doc/intro-micromegas/yarn.lock`
- `doc/high-frequency-observability/package-lock.json`
- `CHANGELOG.md`

## Trade-offs
- **Lockfile refresh vs. `resolutions` pins.** Pins would survive a future `yarn install` that regenerates the lockfile, but each patched version already satisfies its parent's range, so a pin only adds a manifest line to maintain. A pin is reserved for a package yarn will not move on its own.
- **`yarn up -R` per package vs. a full `yarn upgrade`.** A full upgrade would drag in unrelated bumps and a large diff; targeted re-resolution keeps the change reviewable.
- **One batched PR vs. one per package.** All changes are lockfile-only with no coupling, as in the April batch and 9ea304051, so a single PR is used.

## Documentation
`CHANGELOG.md` only. No `mkdocs/` change.

## Testing Strategy
No new automated tests: no behavior changes, only dependency versions.
- `yarn install --immutable` in each yarn project, and `npm ci` in `doc/high-frequency-observability`, to confirm the lockfiles are consistent.
- `analytics-web-app`: `yarn type-check`, `yarn lint`, `yarn test` (it uses `ws` and `cross-spawn` through its tooling).
- `welcome`, `doc/intro-micromegas` and `doc/high-frequency-observability`: their build commands (`yarn build` / `npm run build`), since `dompurify` is exercised at build time through `mermaid` and `terser` minifies the root docs bundle.
- Root: `yarn build` for the docs/grafana workspace that pulls `terser` and `websocket-driver`, if one exists; otherwise rely on `yarn install --immutable`.
- After merge, confirm GitHub re-scans and the alerts close. Do not dismiss any alert that stays open.

## Open Questions
- None blocking. If a lockfile will not move a package without a pin, add the `resolutions` entry and note it in the changelog line.
