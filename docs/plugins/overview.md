# Plugins

Extend Sei with custom tools, workflow hooks, connectors, and native UI panels — without compromising security or rebuilding per platform.

## Installing & Managing Plugins

```bash
sei plugins list
sei plugins install <plugin-name-or-path>
sei plugins enable <plugin-id>
sei plugins disable <plugin-id>
```

Repository-bundled plugins are **disabled by default** until you review their requested permissions and explicitly enable them.

## Writing a Plugin

A Sei plugin can be written in any language and consists of:

1. **Manifest (`sei-plugin.json`)** — Declares plugin metadata, version, entry command, requested permissions, and subscribed hooks.
2. **Lifecycle Hooks** — Subscribe to workspace, session, task, feed, tool, or approval events to automate checks, enrich context, or bridge external tools.
3. **Declarative Native UI** — Return structured UI cards and panels that Sei renders natively across macOS, Windows, Linux, iOS, and Android — with zero custom client-side JavaScript required.

### Minimal `sei-plugin.json` Example

```json
{
  "schemaVersion": 1,
  "id": "acme.release-checklist",
  "name": "Release Checklist",
  "version": "0.1.0",
  "runtime": {
    "command": ["node", "./index.js"]
  },
  "permissions": {
    "hooks": ["task.beforeComplete"],
    "feed": ["postCard"]
  }
}
```

## Security Model

- Plugins declare every capability upfront in `sei-plugin.json`.
- Declarative, data-only, and declarative-UI plugins run no arbitrary code, load no custom webview frames, launch no backend processes, and cannot declare executable MCP servers or bundle executable skills. Any plugin that runs its own backend code, custom webview frame, or native binary (`runtime.command`) is trusted code: it can read your files and use the network, and the install prompt says so.
- Any MCP tools contributed by plugins are hash-pinned against mid-session definition tampering, and any outbound request that uses your stored credentials requires an explicit named grant approved by the user.
