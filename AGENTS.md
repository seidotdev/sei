# Sei

Sei is an Agent Development Environment for running and steering coding agents across machines. This repository owns the public user guides in `docs/` and the Rust workspace under `crates/`.

## Public Documentation

- **Start at the [documentation index](docs/index.md).** Keep each guide in one place. Update the index and incoming links when you add, move, or rename a page.
- **Write for the person doing the work.** State prerequisites, show the action, and explain how to verify the result. Keep private design notes, local paths, and internal implementation details out of the guides.
- **Use the product terms consistently.** Every request enters through a [Bot](docs/guide/bots-and-sessions.md) (`@sei`, a project's built-in Project Coordinator, or a specialist Bot), which delegates execution to a Session in a Workspace. Use [Feed and Tasks](docs/guide/feed-and-tasks.md) for decisions and progress.
- **Keep examples accurate.** When a command, default, or permission changes, update the affected guides and the [CLI reference](docs/cli/commands.md) together. Check examples against the relevant release or CLI help. Label planned behavior clearly.

## Architecture Boundaries

- **One primary binary (`sei`), two runtime roles.** The control plane (`sei daemon`) owns database reads, writes, authorization, and scheduling. The execution plane (`sei worker`) owns vendor CLI processes, Git worktrees, and sandboxes, and never depends on `sei-store`. The relay (`sei-relay`) is a program of its own in [its own repository](https://github.com/seidotdev/sei-relay), and uses nothing of this one.
- **One service of its own.** [`services/telemetry`](services/telemetry/README.md) takes the product telemetry. It and `sei-store` check the same contract, so change `telemetry.json` and [what users are told](docs/guide/security.md) together. Deploying it needs the owner's word.
- **Storage behind async traits.** Control logic accesses persistence only through `sei-store` async domain traits; keep SQL, PRAGMAs, and full-text search internals inside the storage adapter crate.
- **Single-source clients.** Keep `sei-client-core` `wasm32`-clean and sans-I/O. Only its module for web pages connects by itself. All SDKs and native shells build on `sei-client-core` and `sei-client` rather than re-implementing framing or cryptography.
- **Standard open extensions.** Keep built-in services as regular modules in `sei-control` and `sei-worker`; expose third-party extensibility through standard MCP, `SKILL.md`, CLI, webhooks, `sei acp`, and plugins. A plugin never runs inside the daemon: each call is a sandboxed process that gets only what the user approved.
- **Copied files say so.** Another project's name appears only in `NOTICE`, `LICENSE-APACHE` and the header of a file copied from it. That file keeps its license header, with a `Source:` line (the original file's URL with the full commit) and `Modified by Sei.` in the same comment. Its crate has `license = "MIT AND Apache-2.0"` and its own copies of both files. `scripts/check-public.py` checks this.

## Runtime & Security Invariants

- **Immutable history envelopes.** Never `DELETE` timeline rows and never mutate envelope columns (`seq`, `id`, `agent_id`, `channel`, `subagent_key`, `acts_for_role`, `schema_version`, `content_sha256`). Upgrade older rows in memory on read and fence streams newer than `SUPPORTED_MAX_SCHEMA_VERSION` read-only. Sealing is the one exception: when a delegated Session is archived, write its rows as an immutable object through `BlobStore`, verify its digest, then remove the rows from the hot database in the same transaction that records the seal. Content is never changed and never lost.
- **Strict lock order and hot-path discipline.** Acquire locks in one order: per-agent `AdmissionGate` -> per-checkout mutation lock -> single-writer store channel. Keep hot scheduler queries on explicit indexed columns (no `json_each` scans), and never run callbacks or external I/O under a write lock.
- **Dedicated keys and owner-only permissions.** Generate dedicated `0600` X25519/Ed25519 identities inside `$SEI_HOME`; never read or reuse `~/.ssh` keys. Enforce `0600` permissions on `sei.db`, `sei.db-wal`, `sei.db-shm`, and local UDS sockets.
- **Zero secret leakage.** Strip secret-shaped environment variables (`*_TOKEN`, `*_KEY`, `*_SECRET`, `*_PASSWORD`, `AWS_*`, `GH_TOKEN`, `GITHUB_TOKEN`) from child processes by default unless explicitly allowlisted per project. Scrub secrets from tool outputs, provider error bodies, logs, and remote base URLs before persistence.
- **Wire compatibility.** Maintain `N` and `N-1` major wire compatibility in `sei-types`, enforced by the schema breaking-change check in CI. One exception: protocol 2 does not take protocol 1, because the IDs of Sessions changed. Both sides then say which one to upgrade.

## Build & Test Discipline

- **Documentation changes.** Check changed relative links and heading anchors from the referring page. Review examples for secrets and machine-specific values. Run `git diff --check` and inspect new files separately.
- **Test real boundaries.** Write tests for parsers, persistence/immutability invariants, crypto/authz/SSRF boundaries, budget paths, and user-facing regressions. Gate every new or edited test against `test-audit` (no mock-mirroring or source re-assertion). Never alter a human-written test to make it pass; ask first.
- **Rust changes.** Run `cargo check --workspace` at each slice and `cargo test -p <crate> <test>` for touched tests. Run `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings` before finishing.
- **Releases.** Everything here has one version. Raise it with `scripts/release.sh version 0.2.0`, commit, and push to `main`. When the tests have passed there, publish a GitHub release with the tag `v0.2.0` on that commit. This puts the client crates on crates.io and `@sei_dev/sdk` on npm. A published version cannot be taken back, so ask the owner before each release. If a run stops in the middle, run its failed jobs again: what is there already is skipped.
- **First-principles public voice.** Write all code, comments, docs, and commit messages in Sei's own voice; keep third-party product comparisons and private tracking labels out of this repository.
