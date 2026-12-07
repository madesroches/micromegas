# Dependabot Alerts: glob and rsa Plan

## Overview
Four alerts are open (alerts 751 to 754), for two advisories. Three are the same `glob` advisory in three JavaScript projects (alerts 752, 753, 754), and one is `rsa` in `rust/Cargo.lock` (alert 751). The `glob` alerts can be fixed now, but only by crossing major versions, because 14.0.6 is the first patched release and nothing older was backported. The `rsa` alert cannot be fixed today: the patched crate exists, but a released `openidconnect` that uses it does not. The plan fixes the `glob` alerts, leaves `rsa` open and documented, and pre-writes the `rsa` migration for when the upstream release lands.

## Current State (alerts as of 2026-12-07)

| Alert | Package | Manifest | Scope | Locked | Patched in |
|---|---|---|---|---|---|
| 752 | `glob` | `grafana/package.json` (workspace of the root `yarn.lock`) | dev | 8.1.0 | 14.0.6 |
| 754 | `glob` | `yarn.lock` (root) | runtime | 7.2.3 (and 8.1.0 via alert 752's entry) | 14.0.6 |
| 753 | `glob` | `welcome/yarn.lock` | dev | 7.2.3 | 14.0.6 |
| 751 | `rsa` | `rust/Cargo.lock` | runtime | 0.9.10 | 0.10.0 |

`glob` advisory: the absolute `ignore` pattern is bypassed when `root`/`cwd` contains braces. The vulnerable range is `<= 14.0.5`, so every 7.x and 8.x copy is flagged. The 14.0.7 copy already in the root lockfile is fine. We only glob our own source tree in build tooling, so exposure is low, but the alert has to be closed by a version change, not dismissed.

### glob consumers
- Root `yarn.lock`, `glob@^8.0.3`: the `grafana` workspace's direct devDependency (`grafana/package.json:57`), used only by webpack config in `grafana/.config/webpack/utils.ts:4-7` (`import glob from 'glob'` plus `util.promisify`).
- Root `yarn.lock`, `glob@^7.1.4`: `test-exclude@6.0.0`, pulled by `babel-plugin-istanbul@7.0.1` (the latest release; it pins `test-exclude@^6.0.0`) for jest coverage.
- `welcome/yarn.lock`, `glob@^7.1.3`: `rimraf@3.0.2`, pulled by `flat-cache@3.2.0` (eslint 8's cache, `welcome/package.json:39`).
- Everything else already resolves to `glob@14.0.7` through the existing root resolution `"glob@^10.3.10": "^14.0.6"` (`package.json:28`).

`analytics-web-app` and the `doc/*` projects have no vulnerable `glob`.

### rsa
`rsa` enters through three paths (`cargo tree -i rsa@0.9.10`): `jsonwebtoken 11.1.0` (`rust_crypto` feature), `openidconnect 4.0.1`, and the direct dependency in `micromegas-auth` and `analytics-web-srv` (`rust/Cargo.toml:90`; production code in `rust/auth/src/oidc.rs:9-10,326-331`, test key generation elsewhere).

Upstream state:
- `rsa 0.10.0` is published and is the patched version.
- `jsonwebtoken 12.0.0` (2026-11-13) takes `rsa ^0.10` as an optional dependency.
- `openidconnect`: the latest release, 4.1.0, still requires `rsa ^0.9.2` as a non-optional dependency. Upstream `main` merged the bump to `rsa 0.10` on 2026-12-06 but has not published it (the `Cargo.toml` on `main` still says 4.1.0, and there is no newer tag).

The tree keeps `rsa 0.9.10` until `openidconnect` releases. Moving `jsonwebtoken` and our direct dependency alone would put two `rsa` versions in the tree and not close the alert. The advisory is already ignored in `rust/.cargo/audit.toml` for `RUSTSEC-2023-0071`, with a rationale (public-key verification only).

## Design

### glob: bump the one direct consumer, resolve the transitive ones
All fixes are `package.json` changes plus lockfile regeneration, following the precedent of the existing cross-major `glob@^10.3.10` and `minimatch` resolutions.

1. **`grafana` direct dependency.** Raise `glob` to `^14.0.6` in `grafana/package.json`. glob 14 has no default export and a native promise API, so update `grafana/.config/webpack/utils.ts` to `import { glob } from 'glob'` and drop the `util.promisify` wrapper (`globAsync` becomes `glob`). Node 22 is already required by `engines`, which satisfies glob 14's range. `.config/` is scaffolded by Grafana's plugin tooling, so note the local edit in the commit message so a future scaffold update is not a surprise.
2. **`test-exclude` (root).** `test-exclude@6` calls `require('glob')` as a function, which glob 14 cannot satisfy, so a plain `glob@^7.1.4` resolution would break coverage. Instead add a resolution `"test-exclude@^6.0.0": "^8.0.0"`. `test-exclude 8` uses the named `glob` export and depends on `glob ^13.0.6`, so also add `"glob@^13.0.6": "^14.0.6"` to land on the patched copy. Node `20 || >=22` is required, which is already the case.
3. **`rimraf` (welcome).** `rimraf@3` calls `glob` as a function the same way. Add a resolution `"rimraf@^3.0.2": "^6.1.4"` (depends on `glob ^14.0.3`, resolves to 14.0.7, node `20 || >=22`). `flat-cache@3` only uses `rimraf.sync(...)`, which `rimraf 6` still exports. If this proves incompatible, the fallback is upgrading `eslint` to 9 in `welcome`, which is larger and is only done if the resolution fails.

After these, the lockfiles should contain a single `glob` version (14.x) and no 7.x / 8.x entries.

### rsa: stay open for now, pre-stage the migration
Do not use a git dependency or `[patch]` on unreleased `openidconnect` `main`: it also moves `rand` and other crypto crates, and the repo's audit and dependency policy assume released crates. Do not dismiss the alert (project rule). Revisit when `openidconnect` publishes a release that requires `rsa ^0.10`.

When that release exists, the migration is:
- Bump `openidconnect`, `jsonwebtoken` to 12, and `rsa` to 0.10 in `rust/Cargo.toml` together.
- Port `rust/auth/src/oidc.rs:326-331`: `rsa 0.10` replaces `BigUint` with the `crypto-bigint` types, and moves to `rand_core 0.10`, so `RsaPublicKey::new` and the `OsRng` use in tests (`auth/tests/test_utils.rs`, `analytics-web-srv/tests/auth_integration.rs`) need adjusting. The compiler enumerates every call site.
- Remove the `RUSTSEC-2023-0071` ignore from `rust/.cargo/audit.toml`. The `RUSTSEC-2026-0387` and `RUSTSEC-2026-0620` ignores cite the same two crates; recheck whether they can also be dropped.
- Record `jsonwebtoken`'s 12.0.0 major bump as a **Minor breaking change** in the changelog only if our public Rust API changes.

## Implementation Steps
1. Work on the current `sec` branch (already created from `main`); commit the plan first.
2. `grafana/package.json`: `glob` to `^14.0.6`. Edit `grafana/.config/webpack/utils.ts` as above.
3. Root `package.json` `resolutions`: add `"glob@^13.0.6": "^14.0.6"` and `"test-exclude@^6.0.0": "^8.0.0"`. Run `yarn install` at the root, then `yarn why glob` to confirm only 14.x remains.
4. `welcome/package.json` `resolutions`: add `"rimraf@^3.0.2": "^6.1.4"`. Run `yarn install` in `welcome`, then `yarn why glob`.
5. `git diff --stat`: only the manifests, `utils.ts`, and the two lockfiles change.
6. `CHANGELOG.md`, under Unreleased: `**Security:** Move glob to 14.0.6+ in the root and welcome JavaScript lockfiles (grafana workspace dependency, plus test-exclude and rimraf resolutions), clearing the open Dependabot alerts. No SQL changes.`
7. Commit locally. Push or open a PR only on explicit instruction. Alert 751 stays open and stays in the PR description as deliberately not addressed.

## Files to Modify
- `grafana/package.json`
- `grafana/.config/webpack/utils.ts`
- `package.json` (root `resolutions`)
- `yarn.lock`
- `welcome/package.json` (`resolutions`)
- `welcome/yarn.lock`
- `CHANGELOG.md`

Deferred, for the `rsa` migration: `rust/Cargo.toml`, `rust/Cargo.lock`, `rust/auth/src/oidc.rs`, `rust/auth/tests/test_utils.rs`, `rust/analytics-web-srv/tests/auth_integration.rs`, `rust/.cargo/audit.toml`.

## Trade-offs
- **Bump versus ignore for glob.** Exposure is low (build tooling on our own trees), but the project rule is to clear alerts by code and dependency changes, never by dismissal.
- **Resolve `glob@^7.1.4` straight to 14.** Smaller diff, but it breaks `test-exclude@6` and `rimraf@3` at runtime because the default-export function API is gone. Bumping the consumers instead keeps the packages working.
- **Git dependency on unreleased `openidconnect` for rsa.** Closes the alert today, but brings unreleased code and a wider crypto bump into an auth path. A short wait for the release is cheaper.
- **Partial rsa migration now (`jsonwebtoken` 12 and direct `rsa` 0.10 only).** Leaves two `rsa` versions in the tree, still triggers the alert, and gives no benefit.

## Decisions
- Alert 751 (`rsa`) is intentionally left open; the `audit.toml` ignore remains in place until an `openidconnect` release moves to `rsa 0.10`.

## Documentation
`CHANGELOG.md` only. No `mkdocs/` change.

## Testing Strategy
No new automated tests: dependency and build-tooling changes only, and the checks below exercise the existing suites.
- Root: `yarn install --immutable` afterwards and in `welcome`, to confirm the lockfiles are consistent.
- Root, grafana workspace: `yarn workspace micromegas-micromegas-datasource build`, which runs `getEntries()` through the new `glob` call, and its `typecheck`, `lint`, and `test` scripts. The test run should be done with coverage enabled, since that is the `test-exclude` / `babel-plugin-istanbul` path.
- `welcome`: `yarn lint` plus `yarn eslint . --cache`, which writes through `flat-cache` and `rimraf`, then `yarn build`.
- After merge, confirm GitHub re-scans and alerts 752, 753, and 754 close. Do not dismiss anything that stays open, including alert 751.

## Manual Verification
- In the root, `yarn why glob` and `yarn why test-exclude` show only `glob@14.x` and `test-exclude@8.x`. Not automated because it is a one-time lockfile inspection.
- `cd rust && cargo tree -i rsa@0.9.10` still shows the three paths, and `cargo audit` still reports only the ignored `RUSTSEC-2023-0071`. This confirms the `rsa` state is unchanged and still documented.

## Open Questions
- Should the `rsa` alert be tracked by an issue so it is revisited when `openidconnect` releases? `audit.toml` references an existing tracking issue for the broader advisory rollout, so I would reuse that.
- If you would rather clear alert 751 immediately, the only route is a git dependency on `openidconnect` `main`. I recommend against it; say so if you want it anyway.
