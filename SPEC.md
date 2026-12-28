# klaw-ingest Specification

- Pinned `klaw-spec` tag: `v0.1.0` (`https://github.com/klaw-lean4/klaw-spec`)
- Rust toolchain pin: `1.100.1` (`rust-toolchain.toml`)

## Provides

1. **Snapshot Acquisition (`klaw-fetch`, `klaw-fetch-nts`, `scripts/fetch/`)**
   - Fetches law.go.kr OpenAPI XML targets (93 enumerable targets) and NTS tax law documents into deterministic snapshot directory layouts.
   - Supports incremental resume and `--reuse-from` hardlink deduplication for unchanged documents.
2. **XML AST Parsing (`klaw-xml` / `klaw_xml`)**
   - Parses Korean statutory XML into structured article/paragraph/item/subitem (조·항·호·목) ASTs, expiry metadata, and structural signals via typed `serde::Serialize` records.
   - Emits and verifies canonical `klaw-spec` (`v0.1.0`) `klaw.spec.v1.ast` streams (`StreamHeader` + `AstUnit` + `ScopeEnvelope`, `0..=6`/`9` hierarchy alignment, exclusive temp-file staging, strict coordinate/blank-line checks) via `klaw-xml emit-ast` and `klaw-xml verify-ast`.
3. **Snapshot Input Auditing (`klaw-audit`)**
   - Audits raw XML snapshot directories for encoding, well-formedness, and coverage boundaries before downstream compilation.
4. **M4 Assembly Bills Design (`docs/design/assembly-bills.md`)**
   - Design contract for future National Assembly bill ingestion (`klaw.bill_patch.v1`).

## Consumes

- `klaw-spec` (`v0.1.0`): governance tooling (`klaw-gov`) and shared schema contracts.
- External APIs (runtime only, never in CI):
  - `https://www.law.go.kr/DRF` (requires `KLAW_OC` / `--oc-file`)
  - National Tax Service (NTS) public law endpoints

## Invariants

- **No secrets or internal infrastructure leakage**: Zero API keys, private IPs, internal hostnames, or host-specific paths in code, tests, or docs.
- **Offline deterministic tests**: `cargo test --locked --workspace` MUST pass without network access or API keys.
- **No silent test disabling**: Every migrated test must remain active; any test that depended on files moved to another repository must be documented in `MIGRATION.md`.
- **Locked dependency graph**: Root `Cargo.lock` is tracked and verified via `cargo build --locked --workspace` and `cargo test --locked --workspace`.
