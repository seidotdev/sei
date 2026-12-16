# SDK Quickstart

Connect to your local or remote `sei daemon` programmatically to start sessions, stream live updates, respond to Feed cards, or build custom automation.

## Official Packages & Automation Paths

| Target | Package / Interface | Notes |
|---|---|---|
| Rust | `sei-sdk-rs` (`sei-client`) | Native Rust client with local UDS, encrypted WebSocket, keyring, and path selection |
| Browser / Web | `@sei_dev/sdk` (WebAssembly) | Compiled from the same sans-I/O Rust protocol core (~250 KB WASM) over encrypted WebSocket |
| Swift (macOS / iOS) | `SeiSDK` (UniFFI) | Shared native client bindings for desktop and mobile apps |
| Kotlin (Android) | `dev.sei:sdk` (UniFFI) | Shared native client bindings for Android apps |
| Python / Node / Shell scripts | `sei --json` or `sei mcp` | Structured NDJSON CLI and standard MCP interface — no native language extension maintenance required |

All official SDKs share the same encrypted transport and authentication behavior, including automatic local discovery and device-key pairing.

## Browser / Web TypeScript Example

```bash
npm install @sei_dev/sdk
```

```ts
import { SeiClient } from "@sei_dev/sdk";

const sei = await SeiClient.connect();

const session = await sei.sessions.create({
  project: "/path/to/repo",
  agent: "claude",
  prompt: "Audit error handling in src/api and open a summary card in Feed.",
});

for await (const event of sei.sessions.stream(session.id)) {
  if (event.type === "message.delta") {
    console.log(event.text);
  }
}
```

## CLI JSON Automation Example

```bash
sei status --json
sei exec --permission read-only --json "Audit error handling in src/api"
```
