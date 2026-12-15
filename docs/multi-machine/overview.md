# Multi-Machine & Team Setup

Sei uses the **exact same binary and workflow** whether you run on a single laptop, a personal multi-machine home lab, or a shared engineering team.

## Two Deployment Modes

| Mode | Command | When to use |
|---|---|---|
| **Single-Machine** | `sei daemon` | One Mac/Linux/Windows workstation (auto-starts a local Worker on the same machine) |
| **Multi-Machine / Team** | `sei daemon --no-worker` + `sei worker` on compute nodes | One always-on server coordinates 2+ machines (GPU boxes, cloud VMs, laptops, or shared team runners) |

There is no separate "enterprise" or "team" server to learn. Personal multi-machine setups and team workspaces run the same `sei daemon` — the only difference is which devices and teammates are paired to it.

---

## Scaling from One Machine to Large Fleets

Sei scales smoothly from a single laptop to thousands of concurrent agents without changing your workflow:

- **Fast Single-Host Default**: Out of the box, a single `sei daemon` uses local SQLite with a separate, rebuildable search index to sustain hundreds of concurrent agents with low idle memory.
- **Horizontal Multi-Space Scaling**: Split large organizations or business domains into independent Spaces and manage them together from **All Spaces** in the app.
- **Managed PostgreSQL & Object Storage Spaces**: When a single Space needs managed relational storage (such as RDS/PITR backups) or externalized object storage for blobs and sealed delegated Sessions, point the same `sei daemon` to PostgreSQL and S3/R2 object storage. One `sei daemon` owns writes and the local credential proxy at any time — there is no unattended automatic standby failover (avoiding split-brain outbound writes or token-refresh races); on host failure, recover explicitly with `Recover` to advance the Space generation and fence any returning old host. If `Recover` restores a snapshot older than the previous host's last commit, Sei freezes automatic outbound actions and standing approvals until you reconcile pending receipts and explicitly resume them:

```bash
sei daemon --no-worker --db postgres://user:pass@db.internal:5432/sei
```

- **High-Density Compute Workers**: Each `sei worker` connects strictly 1:1 to one Space and multiplexes many isolated agent sandboxes locally using zero-copy worktrees, shared read-only base images, pooled MCP servers, and content-addressed build caches (`sccache`, Bazel, Turborepo). To share one large machine (such as a multi-GPU server) across two independent Spaces without risking cross-Space cache or memory contention, run separate isolated Worker instances with their own `--state-dir` and explicit resource slices (`--max-cpus`, `--max-ram`, `--gpus`).
- **Vendor Cloud Sessions**: Cloud coding sessions hosted by your agent vendors can appear in the same Feed, Tasks, approvals, and workflow tree as your local and self-hosted Workers.
- **Cross-Space & External Federation**: Independent personal, team, or partner Spaces can delegate tasks across organizational boundaries over encrypted peer links or the open A2A protocol — with strict zero-trust boundaries, local sandbox verification of incoming patches, and clearly labeled external Feed cards that cannot impersonate native approval gates.

---

## Adding Remote Workers

1. Start your central daemon on your always-on host:

```bash
# Personal multi-machine server
sei daemon --no-worker

# Team server with a public webhook URL
sei daemon --no-worker --public-url https://sei.example.com
```

2. Generate a worker enrollment token:

```bash
sei worker token create --name gpu-box-1
```

3. On each remote machine, connect a Worker (or bootstrap it in one shot over SSH):

```bash
sei worker join <token>
sei worker install-service   # Optional: keep running across reboots

# Or install and pair a remote host in one step over SSH (SSH closes as soon as pairing finishes)
sei worker bootstrap ssh://gpu-box-1
```

Each persistent remote Worker keeps its own isolated identity inside its state directory (never touching your `~/.ssh` keys), while an `--ephemeral` Worker keeps its identity strictly in memory for the lifetime of the job:

```bash
sei worker join <token> --ephemeral
```

Workers run natively on macOS, Linux, Windows, and WSL. On networks that cannot reach GitHub, install Sei from signed release mirrors.

You can also opt in your phone or tablet as an on-demand mobile Worker when you want agents to assist with mobile tasks (such as notifications, shortcuts, or device actions) within platform permissions.

---

## Switching Spaces, Team Invites & Hand-Off

In Sei, each `sei daemon` is a **Space** (a trusted personal or team workspace where collaborators share projects and environments). You can connect to multiple Spaces at once — for example, your personal Mac Mini (`Personal`) and your company's shared server (`Team Engineering`):

- **Automatic sync with a free Sei Account**: Sign in on macOS, Windows, Linux, iOS, Android, or Web to see all of your Spaces automatically. Planned: invite teammates by email (`sei space invite alice@company.com --preset member` or `observer`) with zero seat fees; until team roles ship, only the Space owner runs and approves work.
- **No-account public-key mode**: Prefer pure local pairing? Skip sign-in and add any Space via QR code or pairing link (`sei space add <pair-link>`).
- **One-tap Space switcher**: Switch between your personal machine and team workspaces instantly from the top-left Space pill (`⌘I` / `⌘1–9`), or open **All Spaces** to clear approvals across every Space at once.
- **One-click Hand-off**: Move a Git branch and summary from your personal Space into a shared team Space without exposing private history or credentials.
- **Automatic capability adaptation**: The app adapts its UI cleanly to each connected Space's enabled features (such as shared triggers or team connectors).

---

## Relay & Self-Hosting

When your phone, laptop, or remote Workers sit behind separate networks without a direct LAN or Tailscale path, **`sei-relay`** provides end-to-end encrypted traversal with zero port forwarding and zero cloud account. You can use the free hosted relay or self-host the 100% open-source `sei-relay` (standalone binary, Docker, or Cloudflare Worker).

See the dedicated **[Relay Guide](../relay.md)** for full setup, security guarantees, and self-hosting configuration.
