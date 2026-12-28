# Migration Log (`klaw-ingest`)

Imported from `klaw-lean4/klaw-lean4@607125d8552e86190ad545dce7369da3eb3c2ee7`.

## Path Mapping

| Source (`klaw-lean4/klaw-lean4`) | Destination (`klaw-lean4/klaw-ingest`) | Notes |
|---|---|---|
| `rust/klaw-audit/` | `crates/klaw-audit/` | Per-crate `Cargo.lock` removed in favor of root workspace `Cargo.lock` |
| `rust/klaw-fetch/` | `crates/klaw-fetch/` | Workspace member; `klaw-xml` dev-dep points to `{ path = "../klaw-xml" }` |
| `rust/klaw-xml/` | `crates/klaw-xml/` | Per-crate `Cargo.lock` removed in favor of root workspace `Cargo.lock` |
| `scripts/fetch/` | `scripts/fetch/` | Updated manifest/target paths from `rust/` to workspace root (`Cargo.toml`, `crates/klaw-fetch/`, `target/`) |
| `LICENSE` | `LICENSE` | Preserved Apache-2.0 license |

## Edits Applied During Split

1. **Workspace root**: Added root `Cargo.toml` (`members = ["crates/*"]`, `resolver = "2"`), `rust-toolchain.toml` (`channel = "1.100.1"`), tracked `Cargo.lock`, and `.gitignore`.
2. **`scripts/fetch/fetch_all_rs.sh`**: Updated `$repo_root/rust/Cargo.toml`, `$repo_root/rust/Cargo.lock`, `$repo_root/rust/target`, and `$repo_root/rust/klaw-fetch/` references to `$repo_root/Cargo.toml`, `$repo_root/Cargo.lock`, `$repo_root/target`, and `$repo_root/crates/klaw-fetch/`.
3. **`crates/klaw-fetch/src/main.rs`**: Replaced RFC1918 test literal the previous RFC1918 class-C test IP literal in `validate_base_url` unit test with `http://10.0.0.1/DRF` so public sensitive-string scanning has zero false positives while preserving non-loopback HTTP rejection coverage.
4. **Crate/script READMEs**: Updated `rust/` path references to `crates/` and root `Cargo.toml` / `target/release/`.
5. **Governance & CI**: Added `.github/workflows/ci.yml`, `scripts/check.sh`, `CODEOWNERS`, issue/PR templates, `SPEC.md`, `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, `CONTRIBUTING.md`, and `docs/design/assembly-bills.md`.

## Moved / Out-of-Scope Tests

- None disabled inside `crates/klaw-audit`, `crates/klaw-fetch`, or `crates/klaw-xml`. All unit and integration tests pass via `cargo test --locked --workspace`.
- Cross-repo Python parity comparison scripts (`compare.py` referencing `ksem/`) remain in their respective downstream/legacy repositories and are not bundled here.
