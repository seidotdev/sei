# SDK Quickstart

Connect to your local or remote `sei daemon` programmatically to start sessions, stream live updates, respond to Feed cards, or build custom automation.

## Official Packages

| Language | Package |
|---|---|
| TypeScript / JavaScript | `@sei_dev/sdk` |
| Python | `sei-sdk` |
| Rust | `sei-sdk` |
| Swift (macOS / iOS) | `SeiSDK` |
| Kotlin (Android / JVM) | `dev.sei:sdk` |

All official SDKs share the same encrypted transport and authentication behavior, including automatic local discovery and device-key pairing.

## TypeScript Example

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
    process.stdout.write(event.text);
  }
}
```

## Python Example

```bash
pip install sei-sdk
```

```python
import asyncio
from sei_sdk import SeiClient

async def main():
    async with await SeiClient.connect() as sei:
        status = await sei.status()
        print("Connected workers:", status.workers)

asyncio.run(main())
```
