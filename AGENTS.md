# AGENTS.md — `klaw-ingest`

## Scope
`klaw-ingest` owns raw legal document acquisition (`klaw-fetch`, `klaw-fetch-nts`), XML AST parsing (`klaw-xml`), and snapshot input auditing (`klaw-audit`).

## Mandatory Checks Before Commit/PR
1. Run `bash scripts/check.sh` and ensure it exits 0 with `CHECK OK`.
2. Ensure zero sensitive strings (private IPs, internal hostnames, host paths, API keys) exist in the diff.
3. Never disable or ignore existing tests silently.
4. Keep `Cargo.lock` updated and tracked whenever dependencies change.
5. Follow `klaw-spec` (`v0.1.0`) commit and PR governance rules (`klaw-gov`).
