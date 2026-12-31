# Sei Documentation

**Sei** is the agent development environment (ADE): one place to plan work, run your favorite coding agents across your machines, and review what they ship.

> Today, Sei is a command-line program for macOS and Linux, and for Windows inside WSL 2. Apps for desktops and phones are planned. Where a guide shows an app, it describes that plan.

---

## Start Here

- **[Install Sei](./getting-started/install.md)** — Build the `sei` command on macOS, on Linux, or on Windows inside WSL 2.
- **[Quickstart](./getting-started/quickstart.md)** — Start Sei, run your first coding session, and connect a second machine.
- **[Supported Coding Agents](./getting-started/agents.md)** — Connect Claude Code, Codex, Pi, and OpenCode.

---

## Everyday Workflow

- **[Feed & Tasks](./guide/feed-and-tasks.md)** — Answer agent questions and approvals in Feed; organize direct tasks, tracked issues, triggers, and long-running goals in Tasks.
- **[Bots & Delegated Sessions](./guide/bots-and-sessions.md)** — Coordinate every request through Bots while inspecting, steering, or taking over their delegated Sessions.
- **[Triggers & Automations](./guide/triggers.md)** — Run agents on schedules, pull requests, CI failures, Slack messages, or webhooks.
- **[Security & Approvals](./guide/security.md)** — Understand how Sei protects credentials, keeps repository-supplied settings off until you approve them, gates sensitive actions, and what goes out by itself.

---

## Multi-Machine Setup

- **[Multi-Machine Setup](./multi-machine/overview.md)** — Grow seamlessly from one computer to a multi-machine fleet of remote Workers and use several Spaces side by side.
- **[Relay & Self-Hosting](./relay.md)** — Connect across firewalls without port forwarding, through the free official relay or one that you run yourself.
- **[Notices on Your Phone](./push.md)** — For applications: let a gateway wake a phone without letting it read anything.

---

## Reference & Extensibility

- **[CLI Reference](./cli/commands.md)** — Essential `sei` commands for daemons, workers, triggers, and diagnostics.
- **[Extensions (MCP, Skills, ACP & Plugins)](./plugins/overview.md)** — Extend Sei with standard MCP servers, `SKILL.md` skills, webhooks, `sei acp`, and plugins.
- **[Write a Plugin](./plugins/write.md)** — Make a package that Sei runs in a sandbox, in any language.
- **[SDK Quickstart](./sdk/quickstart.md)** — Automate and integrate with Sei from Rust, Swift, Kotlin, Web/WASM, or `sei --json`.
- **[Operations](./sdk/operations.md)** — Everything that a client can ask of a Space, with its arguments.
- **[Troubleshooting](./troubleshooting/index.md)** — Diagnose connection issues and understand why a trigger did not run.
