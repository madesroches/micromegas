# jsonwebtoken 12 / openidconnect 4.1 Upgrade Plan

## Overview
Upgrade `jsonwebtoken` 11.1 to 12.0 and `openidconnect` 4.0 to 4.1, and drop the direct `rsa` dependency from production code. This clears the `RUSTSEC-2026-0387` and `RUSTSEC-2026-0620` advisory ignores (both fixed by the newer RustCrypto crates these releases pull in). It does not fix Dependabot alert 751: `openidconnect` 4.1.0 still requires `rsa ^0.9.2`, so `rsa 0.9.10` stays in the lockfile until upstream releases the `rsa 0.10` bump. That residual is tracked in issue 1877.

Earlier plans held this bump back because `multiple-versions = "deny"` in `rust/deny.toml` rejects the duplicate crates it adds. A scratch experiment shows the duplicate set shrinks from 23 crates to 8 when `openidconnect` moves too, and every remaining one is attributable to a single cause that gets a single, clearly-labelled skip group.

## Current State
- `rust/Cargo.toml:66` `jsonwebtoken = "11.1"` (`rust_crypto`), `:74` `openidconnect = "4.0"`, `:61` `hmac = "0.12"`, `:90` `rsa = "0.9.10"`.
- `jsonwebtoken` is used only by `rust/auth/src/oidc.rs` (RS256 verification via `decode`, `decode_header`, `DecodingKey`) and in tests (`auth/tests/test_utils.rs`, `analytics-web-srv/tests/auth_integration.rs`).
- `rust/auth/src/oidc.rs:296-337` `jwk_to_decoding_key` base64-decodes the JWK `n`/`e`, builds an `rsa::RsaPublicKey`, re-encodes it as PKCS#1 PEM, then calls `DecodingKey::from_rsa_pem`. This is the only production use of `rsa` (`oidc.rs:9-10`).
- `rsa` is also used by test key generation: `auth/tests/oidc_tests.rs`, `auth/tests/test_utils.rs`, `analytics-web-srv/tests/auth_integration.rs`.
- `rust/auth/src/oauth_state.rs` uses `hmac` 0.12 with `sha2` 0.10.
- `rust/.cargo/audit.toml` ignores `RUSTSEC-2023-0071` (rsa), `RUSTSEC-2026-0387` (crypto-bigint 0.5.5) and `RUSTSEC-2026-0620` (curve25519-dalek 4.1.3); the last two are described as held back by `deny.toml`.

## Design

### Dependency versions
- `jsonwebtoken` to `12.0`, `openidconnect` to `4.1`.
- Leave `hmac` at 0.12 and `sha2` at 0.10. Bumping `hmac` to 0.13 needs `sha2` 0.11 (the scratch build fails on mismatched `digest` versions), and gains nothing: `hmac` 0.12 stays in the tree through both `sqlx-postgres` -> `hkdf` and `openidconnect` 4.1.0 (which requires `hmac 0.12.1` and `sha2 0.10.6`), so the duplicate remains either way.
- Replace the direct `rsa` dependency in production code with `DecodingKey::from_rsa_components(n, e)`, which takes the base64url `n`/`e` strings straight from the JWK. This deletes the base64 decode, `BigUint`, `RsaPublicKey` and PEM round-trip in `jwk_to_decoding_key`, and sidesteps the `rsa 0.10` API change (`rsa::BigUint` no longer exists at the crate root). `from_rsa_components(&str, &str)` exists in 12.0.0 and uses the same base64url (no pad) engine as the current code. Malformed keys now fail at `decode` instead of at key build (`RsaPublicKey::new` used to validate); the token is still rejected because the key loop in `oidc.rs` (488-500) collects both into `key_error`.
- Keep `rsa` only as a dev-dependency for test key generation, moved to `0.10` (port `OsRng`/`RsaPrivateKey::new` call sites to the new `rand_core` API) so the tests run against the same `rsa` that `jsonwebtoken` links. Making it a dev-dependency also means no production binary links a direct `rsa`.

### deny.toml
Remaining duplicates after the bump, all from `openidconnect` 4.1.0 requiring `rsa ^0.9.2` while `jsonwebtoken` 12 and the test code use `rsa 0.10`: `rsa`, `pkcs1`, `pkcs8`, `spki`, `der`, `pem-rfc7468`, `signature`. Plus `hmac` (0.12 via sqlx's `hkdf` and via `openidconnect` 4.1.0, 0.13 via `jsonwebtoken`). Add them to `bans.skip` as one commented group stating the removal condition ("an `openidconnect` release on `rsa ^0.10`"), `hmac` with its own comment naming both `sqlx-postgres` -> `hkdf` and `openidconnect`, removable only once both move. `sha2` is already in `bans.skip`.

### audit.toml
- Remove the `RUSTSEC-2026-0387` and `RUSTSEC-2026-0620` ignores once `cargo audit` passes without them (verify, do not assume).
- Keep `RUSTSEC-2023-0071`; refresh its comment: the path is now `openidconnect` only (`jsonwebtoken` and our direct dependency no longer bring in 0.9), and replace the stale "#1246" reference with "#1877". Removal condition unchanged.

## Implementation Steps
1. `rust/Cargo.toml`: bump `jsonwebtoken` and `openidconnect`; set `rsa = "0.10"` in `[workspace.dependencies]`; in `rust/auth/Cargo.toml` move `rsa.workspace = true` from `[dependencies]` to `[dev-dependencies]` (`analytics-web-srv` already lists it as a dev-dependency).
2. `rust/auth/src/oidc.rs`: rewrite `jwk_to_decoding_key` to use `from_rsa_components`; drop the `rsa` imports (`oidc.rs:9-10`); keep `base64`, still used at `oidc.rs:418`.
3. Port test key generation to `rsa 0.10` in `auth/tests/test_utils.rs`, `auth/tests/oidc_tests.rs` and `analytics-web-srv/tests/auth_integration.rs`.
4. `rust/deny.toml`: add the skip groups above. `cargo deny check bans` must pass with no `unnecessary-skip` warning.
5. `rust/.cargo/audit.toml`: drop the two ignores, refresh the `RUSTSEC-2023-0071` comment (including "#1246" -> "#1877"). `cargo audit` must pass.
6. Run `cargo fmt`, `cargo clippy --workspace -- -D warnings`, `cargo test` for `micromegas-auth` and `analytics-web-srv`.
7. `CHANGELOG.md` under Unreleased, `**Dependencies:**` entry: bumps, removal of the direct `rsa` production dependency, ignores cleared, the `rsa 0.9` residual via `openidconnect` remains, tracked in #1877. **Minor breaking change** clause only if a public `micromegas-auth` item changes (none expected). No SQL changes.
8. Commit locally; push only on explicit instruction.

## Files to Modify
- `rust/Cargo.toml`, `rust/Cargo.lock`
- `rust/auth/Cargo.toml`, `rust/analytics-web-srv/Cargo.toml`
- `rust/auth/src/oidc.rs`
- `rust/auth/tests/test_utils.rs`, `rust/auth/tests/oidc_tests.rs`, `rust/analytics-web-srv/tests/auth_integration.rs`
- `rust/deny.toml`, `rust/.cargo/audit.toml`
- `CHANGELOG.md`

## Trade-offs
- **Wait for `openidconnect` on `rsa 0.10`** (the earlier decision): zero duplicates, but delays clearing two advisories for an unknown time. Rejected now that the duplicate set is small and attributable.
- **Keep the PEM round-trip and port to `rsa 0.10`:** works but keeps a production `rsa` dependency and more code for no benefit.

## Decisions
- Alert 751 stays dismissed (issue 1877 tracks the real fix).

## Documentation
`CHANGELOG.md` only. No `mkdocs/` change.

## Testing Strategy
- Existing `micromegas-auth` unit and integration tests exercise JWK -> `DecodingKey` -> RS256 verification (`auth/tests/oidc_tests.rs`, `analytics-web-srv/tests/auth_integration.rs`); these existing non-ignored tests are the regression coverage for JWK `n`/`e` -> `DecodingKey` -> RS256 and for the `from_rsa_components` rewrite.
- `cargo deny check bans` and `cargo audit` as gates (steps 4-5).

## Open Questions
- Should Dependabot alert 751 be reopened? Project policy says never dismiss Dependabot alerts, but it was dismissed as a one-off exception tracked in issue 1877; the Decisions line "Alert 751 stays dismissed" does not record who approved it.
- Test key generation port to `rsa 0.10` (Design, Implementation step 3): `rsa::rand_core::OsRng` is gone, and `n().to_bytes_be()` becomes a `BoxedUint` with fixed-width `to_be_bytes()` (use `n_bytes()`/`e_bytes()` for JWK fields to get trimmed `AQAB`). Should option (a) be applied: dev-dep `getrandom = { version = "0.4", features = ["sys_rng"] }` with `RsaPrivateKey::new(&mut getrandom::SysRng, 2048)`, rather than (b) no new dep, `RsaPrivateKey::generate()` (3072-bit, slower tests)?
