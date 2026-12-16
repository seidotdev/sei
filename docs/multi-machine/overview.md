# Multi-Machine Setup

Sei uses the **exact same binary and workflow** whether you run on a single laptop or a multi-machine personal fleet.

## Two Deployment Modes

| Mode | Command | When to use |
|---|---|---|
| **Single-Machine** | `sei daemon` | One Mac/Linux/Windows workstation (auto-starts a local Worker on the same machine) |
| **Multi-Machine** | `sei daemon --no-worker` + `sei worker` on compute nodes | One always-on server coordinates 2+ machines (GPU boxes, cloud VMs, or extra workstations) |

There is no separate server product to learn. A single workstation and a multi-machine fleet run the same `sei daemon` inside one owner trust domain.

---

## Scaling from One Machine to Multiple Hosts

Sei scales cleanly without adding external database infrastructure:

- **Fast Single-Backend SQLite**: Every `sei daemon` uses local SQLite with a separate, rebuildable full-text search index and local content-addressed object storage (for attachments, non-Git checkpoints, and sealed delegated Sessions).
- **Horizontal Multi-Space Scaling**: Split independent projects or environments into separate Spaces (one `sei daemon` per Space) and manage them together from **All Spaces** in the app.
- **High-Density Compute Workers**: Each `sei worker` connects strictly 1:1 to one Space and multiplexes isolated OS sandboxes locally using zero-copy Git worktrees and isolated `.git` metadata. To share one large machine (such as a multi-GPU server) across two independent Spaces without risking cross-Space contention, run separate isolated Worker instances with their own `--state-dir` and explicit resource slices (`--max-cpus`, `--max-ram`, `--gpus`).
- **Cross-Space Hand-Off & MCP**: Independent Spaces stay strictly isolated. Move a Git branch and summary across Spaces with explicit **Hand-off**, or connect authorized capabilities over standard `sei mcp`.

---

## Adding Remote Workers

1. Start your central daemon on your always-on host:

```bash
# Personal multi-machine server
sei daemon --no-worker

# With a public webhook URL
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

Workers run natively on macOS, Linux, Windows, and WSL. On networks that cannot reach GitHub, install Sei from signed release mirrors. Mobile apps (`iOS` and `Android`) stay pure thin clients with zero local execution surface.

---

## Switching Spaces & Hand-Off

In Sei, each `sei daemon` is a **Space**. You can connect to multiple Spaces at once — for example, your home workstation (`Home`) and a lab server (`Lab`):

- **Direct public-key pairing**: Pair any Space with a QR code or one-time pairing link (`sei space add <pair-link>`) — zero cloud account required.
- **One-tap Space switcher**: Switch between Spaces instantly from the top-left Space pill (`⌘I` / `⌘1–9`), or open **All Spaces** to clear approvals across every Space at once.
- **One-click Hand-off**: Move a Git branch and summary from one Space into another without exposing private history or credentials.
- **Automatic capability adaptation**: The app adapts its UI cleanly to each connected Space's enabled features.

---

## Relay & Self-Hosting

When your phone, laptop, or remote Workers sit behind separate networks without a direct LAN or Tailscale path, **`sei-relay`** provides end-to-end encrypted traversal with zero port forwarding and zero cloud account. You can use the free hosted relay or self-host the 100% open-source Rust `sei-relay` (standalone binary or Docker).

See the dedicated **[Relay Guide](../relay.md)** for full setup, security guarantees, and self-hosting configuration.
