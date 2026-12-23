# Extensions (MCP, Skills, ACP & Plugins)

Extend Sei using open standards — **MCP servers**, **`SKILL.md` skills**, **CLI/webhooks**, and **`sei acp`** — or with **plugins** that run alone in a sandbox. None of them puts code into Sei itself or into its apps.

## Standard Extension Paths

1. **MCP Servers** — [Connect external tools](../cli/commands.md#tools-that-your-agents-share) over standard stdio or HTTP MCP. Sei pins approved tool definitions by cryptographic hash, and agents never get the server's login.
2. **Skills (`~/.agents/skills` & Repository Skills)** — Share reusable workflows with `SKILL.md` files across every coding CLI you run in Sei. Personal skills in `~/.agents/skills` load by default; repository-bundled skills stay disabled until you review and approve them.
3. **Editor & Tool Integration (`sei acp` & `sei --json`)** — Drive Sei from compatible editors over the Agent Client Protocol (`sei acp`, which can lend a Bot its MCP servers for one message at a time) let other programs suggest Tasks over MCP (`sei mcp serve`), or script workflows cleanly via `sei --json` and webhooks.
4. **Plugins** — [Install a package](../cli/commands.md#plugins) that offers your agents something new or looks after work between events, or [write one](./write.md) in any language. It gets nothing that you did not approve.
5. **Native Deck Cards** — Sei renders built-in native cards (`Gate`, `Form`, `Plan`, `Diff`, `Decision`, `Return Brief`, and `Race Compare`) across macOS, Windows, Linux, iOS, and Android with zero client-side script execution.

## Security Model

- Repository-supplied hooks, `.mcp.json` entries, skills, and triggers are **disabled by default** until you explicitly review and approve them.
- Approved MCP tools are hash-pinned against mid-session definition tampering; a tool that changed is held back until you look at it with `sei mcp pins <server>` and approve it with `sei mcp trust`.
- Outbound requests that use stored credentials pass through Sei's credential proxy and require explicit named grants approved by the Space owner.

## Talk to a Bot from Your Editor

Editors that speak the Agent Client Protocol, such as Zed, can start `sei acp` as an agent. In Zed's settings:

```json
{ "agent_servers": { "Sei": { "type": "custom", "command": "sei", "args": ["acp", "--agent", "@sei"] } } }
```

Give the full path of `sei` if the editor does not find it.

- **One conversation** — A Bot has one conversation, so a new thread in the editor goes on with it. Load the thread to see what was said before.
- **Closing the editor stops nothing** — The answer is in the conversation when you come back. The editor's stop button stops the turn.
- **Suggested work waits** — A message from an editor never starts a Task by itself, not even one you name, because an editor can also be run by a program. Approve it with `sei bot proposals approve` or `sei feed respond`.
- **Text only** — You can attach files as text. Images and audio are refused.

### Tools that the editor lends

If your editor has MCP servers, it offers them to the Bot. The Bot has them for the message you send and no longer.

- Sei starts a server when the Bot first uses it, as your own user and with the variables that the editor gives. It stops the server, and everything the server started, when the answer is complete.
- While the Bot answers, `sei acp` renews the loan. If the editor crashes, the loan ends within 30 seconds, and the Bot is told to go on without the tools.
- Sei does not store how to start a server or its variables, and takes the values of the variables out of what the Bot reads. What a tool answers becomes part of the conversation, like any other tool result.
- Only servers that run as a program on this machine work. A configuration that also has servers with a URL is refused when the conversation opens; leave those out. A paired device cannot lend tools.

## Let Other Programs Suggest Tasks

A program that can use MCP servers, such as a coding agent or a notes app, can hand work to Sei. Add this server to its settings:

```json
{ "mcpServers": { "sei": { "command": "sei", "args": ["mcp", "serve"] } } }
```

It gets three tools and nothing else of Sei:

| Tool | What it does |
|---|---|
| `sei_projects` | Lists your projects, with their folders |
| `sei_submit_task` | Suggests a Task: a title, and if needed what the agent has to know and how to tell that it is done. It gets the ID of the Task at once |
| `sei_task` | Says how far a Task is that this program submitted, such as `waits for the user's approval` or `running`. It does not say what was written in it |

- **Nothing starts before you approve it** — A suggestion shows in `sei feed list` with its whole text. `sei feed respond <task-id> approve --seen <version>` approves it and starts it if its Bot can start it now. `sei tasks approve <task-id>` only approves it. The next suggestion needs its own approval.
- **Sending it twice is safe** — The program names each request with a key. If it does not know whether a request arrived, it sends the same one again and gets the same Task. The same key with other content is refused.
- **An emergency stop also stops this** — No new suggestion gets in until you release it.
