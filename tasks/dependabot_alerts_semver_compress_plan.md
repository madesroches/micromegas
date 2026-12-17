# Dependabot Alerts: semver, klauspost/compress, rsa Plan

## Overview
Eight alerts are open (751, 755, 758, 761 to 765), for three advisories. Seven are fixable by in-range lockfile updates: `semver` (ReDoS in range parsing) in six yarn lockfiles (root, `welcome`, the three `doc/*` projects and `analytics-web-app`) and `github.com/klauspost/compress` (zstd panic on two-block frames) in the Grafana plugin's Go module. The eighth, `rsa` (alert 751), is still blocked upstream and stays open. The plan fixes the seven and leaves `rsa` open and documented, as the previous plan did.

## Current State (alerts as of 2026-12-17)

| Alert | Package | Manifest | Locked | Patched in |
|---|---|---|---|---|
| 765 | `semver` | `yarn.lock` (root) | 7.7.3 | 7.8.6 |
| 758 | `semver` | `yarn.lock` (root) | 6.3.1 | 6.3.2 |
| 764 | `semver` | `welcome/yarn.lock` | 7.8.0 and 7.7.4 | 7.8.6 |
| 763 | `semver` | `doc/unified-observability-for-games/yarn.lock` | 7.8.0 | 7.8.6 |
| 762 | `semver` | `doc/notebooks/yarn.lock` | 7.8.0 | 7.8.6 |
| 761 | `semver` | `doc/intro-micromegas/yarn.lock` | 7.8.0 | 7.8.6 |
| 755 | `klauspost/compress` | `grafana/go.mod` (and `go.sum`) | 1.18.7 (indirect) | 1.20.2 |
| 751 | `rsa` | `rust/Cargo.lock` | 0.9.10 | 0.10.0 |

### semver
Every consumer asks for a caret range that already admits the patched release: `^6.3.1` (babel, in the root lockfile) and `^7.3.5`, `^7.5.3`, `^7.5.4`, `^7.6.0`, `^7.7.x` (typescript-estree, css-loader, node-gyp, make-dir, istanbul, grafana e2e-selectors, and others). The 7.x ranges admit 7.8.6 and `^6.3.1` admits 6.3.2, so no `resolutions` entry and no cross-major move is needed. This is a lockfile-only refresh. The root `package.json` and `welcome/package.json` have no `semver` pin today.

### klauspost/compress
It is an indirect dependency (`grafana/go.mod:50`), reached through `github.com/apache/arrow/go/v12/arrow/ipc` → `compress/zstd` (`go mod why`), used by `pkg/flightsql`. The module requires `go 1.25` as of v1.20.2, and `grafana/go.mod` is on `go 1.26.0`, so no toolchain change is needed. Releases go up to v1.21.0; the latest 1.20.x patch release is v1.20.5.

### rsa
Unchanged from the previous plan (`tasks/completed/dependabot_alerts_glob_rsa_plan.md`). `rsa 0.10.0` is the patched release, and `jsonwebtoken 12.0.0` takes `rsa ^0.10`, but the latest `openidconnect` release (4.1.0, 2026-10-31) still requires `rsa ^0.9.2`, so the tree cannot hold a single patched `rsa`. `rsa` also stays reachable through `micromegas-auth` and `analytics-web-srv`, which depend on it directly. The advisory is ignored in `rust/.cargo/audit.toml` (`RUSTSEC-2023-0071`) with a rationale.

## Design

### semver
Run `yarn up -R semver` in each of the six lockfile roots (root, `welcome`, the three `doc/*` projects, and `analytics-web-app`, a separate yarn project with its own lockfile; the root lockfile covers both alerts 758 and 765). `-R` re-resolves within the existing ranges, so only `yarn.lock` files change. Afterwards `yarn why semver` should show only 6.3.2 and 7.8.6 (root, `analytics-web-app`) and 7.8.6 (others). If a project still holds a stale entry because a consumer's range excludes the patched version, add a targeted resolution for that range, following the existing precedent in the root `resolutions` block.

### klauspost/compress
In `grafana/`, run `go get github.com/klauspost/compress@v1.20.5` followed by `go mod tidy`. Keep it as an indirect requirement; `go.mod` and `go.sum` are the only changes.

### rsa
Leave open. Re-check `openidconnect` on crates.io when implementing: if a release requiring `rsa ^0.10` exists by then, fold the `openidconnect` and `jsonwebtoken` bump, plus the direct `rsa` dependency (`rust/Cargo.toml:90`), into this change and drop the `audit.toml` ignores it clears. Otherwise do not use a git dependency or `[patch]`, and do not dismiss the alert.

## Implementation Steps
1. Work on the existing `dependabot-alerts-semver-compress` branch (never `main`).
2. Root: `yarn up -R semver`, then `yarn why semver`.
3. `welcome`, `doc/unified-observability-for-games`, `doc/notebooks`, `doc/intro-micromegas`, `analytics-web-app`: the same command in each.
4. `grafana/`: `go get github.com/klauspost/compress@v1.20.5 && go mod tidy`.
5. Re-check upstream `openidconnect` for an `rsa ^0.10` release (see rsa above).
6. `CHANGELOG.md`, under Unreleased: `**Security:** Update semver in the JavaScript lockfiles and klauspost/compress in the Grafana plugin's Go module, clearing the open Dependabot alerts. No SQL changes.`
7. Verify `git status` shows only lockfiles, `grafana/go.mod`, `grafana/go.sum` and `CHANGELOG.md`, with no stray `.eslintcache` or yarn cache files.
8. Commit locally. Push or open a PR only on explicit instruction.

## Files to Modify
- `yarn.lock`
- `welcome/yarn.lock`
- `doc/unified-observability-for-games/yarn.lock`
- `doc/notebooks/yarn.lock`
- `doc/intro-micromegas/yarn.lock`
- `analytics-web-app/yarn.lock`
- `grafana/go.mod`, `grafana/go.sum`
- `CHANGELOG.md`

## Trade-offs
- **A `semver` resolution instead of `yarn up -R`.** A resolution pins the floor permanently and survives later lockfile regeneration, but it adds a block entry per range and per major (6 and 7). Existing ranges already admit the patched releases, so a lockfile refresh is enough and keeps `package.json` untouched.
- **`compress` to v1.20.2 exactly versus the latest 1.20.x patch.** The minimum clears the alert; the latest 1.20 patch gets later zstd fixes for the same risk, and Go's minimal version selection makes the extra bump free for the plugin.

## Decisions
- Alert 751 (`rsa`) stays open unless an `openidconnect` release on `rsa ^0.10` exists at implementation time; it is tracked under #1246 and never dismissed.
- A git dependency on unreleased `openidconnect` was rejected, as before.

## Documentation
`CHANGELOG.md` only. No `mkdocs/` change.

## Testing Strategy
No new automated tests: dependency refreshes only, and the existing suites and builds exercise them.
- `yarn install --immutable` in each of the six JS roots (root, `welcome`, three `doc/*`, `analytics-web-app`), to confirm lockfile consistency.
- Root, grafana workspace: `yarn workspace micromegas-micromegas-datasource build`, `typecheck`, `lint`, and `test:ci --coverage` (semver is used by istanbul and typescript-estree in these paths).
- `welcome`: `yarn lint` and `yarn build`. `analytics-web-app`: `yarn lint` and `yarn build`.
- `grafana/`: `go build ./...` and `go test ./...`, which cover the `zstd` path used by Arrow IPC decoding.
- After merge, confirm GitHub re-scans and alerts 755, 758 and 761 to 765 close.
