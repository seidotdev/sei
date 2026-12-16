# Extensions (MCP, Skills & ACP)

Extend Sei using open standards — **MCP servers**, **`SKILL.md` skills**, **CLI/webhooks**, and **`sei acp`** — without installing an embedded plugin runtime or shipping custom client JavaScript.

## Standard Extension Paths

1. **MCP Servers (`sei mcp` & Worker-Managed MCP)** — Connect external tools and data sources over standard stdio or HTTP MCP. Sei pins approved tool definitions by cryptographic hash and strips secrets from agent environments.
2. **Skills (`~/.agents/skills` & Repository Skills)** — Share reusable workflows with `SKILL.md` files across every coding CLI you run in Sei. Personal skills in `~/.agents/skills` load by default; repository-bundled skills stay disabled until you review and approve them.
3. **Editor & Tool Integration (`sei acp` & `sei --json`)** — Drive Sei from compatible editors over the Agent Client Protocol (`sei acp`, including 30-second ephemeral `TemporaryMcp` attachments run on the Worker) or script workflows cleanly via `sei --json` and webhooks.
4. **Native Deck Cards** — Sei renders built-in native cards (`Gate`, `Form`, `Plan`, `Diff`, `Decision`, `Return Brief`, and `Race Compare`) across macOS, Windows, Linux, iOS, and Android with zero client-side script execution.

## Security Model

- Repository-supplied hooks, `.mcp.json` entries, skills, and triggers are **disabled by default** until you explicitly review and approve them.
- Approved MCP tools are hash-pinned against mid-session definition tampering; any drift quarantines the server until you run `sei mcp trust <server>`.
- Outbound requests that use stored credentials pass through Sei's credential proxy and require explicit named grants approved by the Space owner.
