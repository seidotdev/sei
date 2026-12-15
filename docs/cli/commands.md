# CLI Reference

Every runtime role and day-to-day command lives inside the single `sei` binary.

## Daemon & Worker

| Command | Description |
|---|---|
| `sei daemon` | Start Sei in single-machine mode (control server + local Worker) |
| `sei daemon --no-worker` | Start a control-only server for multi-machine or team setups (supports `--db postgres://...` for high-availability Spaces) |
| `sei daemon --offline` | Run strictly offline with zero external network access |
| `sei daemon install-service` | Install `sei daemon` as an OS background service |
| `sei worker join <token>` | Connect this machine as a remote Worker to one Space (supports `--state-dir`, `--max-cpus`, `--max-ram`, `--gpus` for isolated multi-Space slices on one host) |
| `sei worker join <token> --ephemeral` | Run a one-shot Worker that exits after its job (keeps its identity in memory only) |
| `sei worker bootstrap ssh://<host>` | Install and pair a remote Worker in one step over SSH (disconnects SSH immediately after pairing) |
| `sei worker install-service` | Install `sei worker` as an OS background service |

## Account, Spaces & Pairing

| Command | Description |
|---|---|
| `sei login` | Sign in to your free Sei Account (syncs Spaces & email invites; private keys stay local) |
| `sei logout` | Sign out of your Sei Account (existing paired local keys keep working) |
| `sei space list` | List connected Spaces |
| `sei space switch <name>` | Switch active Space in the CLI |
| `sei space invite <email>` | Planned: invite a teammate to a Space (`--preset admin\|member\|observer`). In the first release, only the Space owner runs and approves work |
| `sei space set-relay <url>` | Move a Space to another relay; paired devices reconnect without re-pairing |
| `sei pair` | Display a QR code / pairing link for no-account public-key pairing |
| `sei devices approve <code>` | Approve a new device's 6-digit verification code |
| `sei devices list` | List all paired devices and Workers |
| `sei devices revoke <id>` | Immediately revoke a device's access |

## Agents

| Command | Description |
|---|---|
| `sei agents setup` | Detect or install supported coding CLIs |
| `sei agents list` | List detected coding agents, versions, and health |
| `sei usage` | Check provider usage, budget reservations, and account pool status |
| `sei mcp pins` | Inspect pinned MCP tool hashes and quarantined drift |
| `sei mcp trust <server>` | Review and approve pinned MCP tool definitions after a change |

## Triggers & Diagnostics

| Command | Description |
|---|---|
| `sei triggers init` | Scaffold `.sei/triggers/` in the current Git repository |
| `sei triggers deploy` | Register repository triggers with your active daemon |
| `sei triggers export` | Export active trigger definitions to YAML |
| `sei status` | Show daemon status, connected Workers, and active sessions |
| `sei doctor` | Run health checks across agents, network, and storage |
| `sei doctor --bundle` | Export a redacted diagnostic bundle (including fleet health snapshots) for bug reports |
| `sei debug replay <session-id>` | Deterministically replay captured session events offline without spending model credits |

## Scripting, MCP & ACP

| Command | Description |
|---|---|
| `sei acp` | Expose Sei over the Agent Client Protocol (ACP) for compatible editors and tools |
| `sei mcp` | Expose explicitly allowlisted Bot capabilities over local stdio or owner-only socket with per-client capability tokens, budget limits, data-destination checks, and two-stage `acceptance_id` receipts (no premature Task before Gate approval; strict conflict rejection on same-key different-params) *(planned)* |
