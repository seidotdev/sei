# Sei Documentation

**Sei** is the agent development environment (ADE): one place to plan work, run your favorite coding agents across your machines, and review what they ship — from your desktop or phone.

---

## Start Here

- **[Install Sei](./getting-started/install.md)** — Install the `sei` CLI and native apps for macOS, Windows, Linux, iOS, and Android.
- **[Quickstart](./getting-started/quickstart.md)** — Start your first coding session and pair your phone in under 3 minutes.
- **[Supported Coding Agents](./getting-started/agents.md)** — Connect Claude Code, Codex, Pi, and any ACP-compatible coding CLI.

---

## Everyday Workflow

- **[Feed & Tasks](./guide/feed-and-tasks.md)** — Answer agent questions and approvals in Feed; organize direct tasks, tracked issues, triggers, and long-running goals in Tasks.
- **[Intent Bar](./guide/intent-bar.md)** — Dispatch work, switch projects, or find any conversation from one universal command bar.
- **[Sessions & Bots](./guide/bots-and-sessions.md)** — Know when to spin up a disposable Session versus a persistent Bot.
- **[Triggers & Automations](./guide/triggers.md)** — Run agents on schedules, pull requests, CI failures, Slack messages, or webhooks using `.sei/triggers/*.yml`.
- **[Security & Approvals](./guide/security.md)** — Understand how Sei protects credentials, keeps repository-supplied settings off until you approve them, and gates sensitive actions.

---

## Multi-Machine Setup

- **[Multi-Machine Setup](./multi-machine/overview.md)** — Grow seamlessly from one computer to a multi-machine fleet of remote Workers and switch Spaces with one tap.
- **[Relay & Self-Hosting](./relay.md)** — Connect across firewalls without port forwarding using the free zero-account relay or your own 100% open-source self-hosted `sei-relay`.

---

## Reference & Extensibility

- **[CLI Reference](./cli/commands.md)** — Essential `sei` commands for daemons, workers, triggers, and diagnostics.
- **[Extensions (MCP, Skills & ACP)](./plugins/overview.md)** — Extend Sei with standard MCP servers, `SKILL.md` skills, webhooks, and `sei acp`.
- **[SDK Quickstart](./sdk/quickstart.md)** — Automate and integrate with Sei from Rust, Swift, Kotlin, Web/WASM, or `sei --json`.
- **[Troubleshooting](./troubleshooting/index.md)** — Diagnose connection issues and understand why a trigger did not run.
