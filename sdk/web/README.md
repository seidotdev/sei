# @sei_dev/sdk

Use a [Sei](https://github.com/seidotdev/sei) Space from a web page: pair with it, make requests, and follow a Session while it works.

```ts
import { SeiClient, newKey, pair } from "@sei_dev/sdk";

// Once, with the link that `sei device pair` prints. Keep the text it gives.
const space = await pair(invitation, { label: "My page" });
```

The [SDK Quickstart](https://github.com/seidotdev/sei/blob/main/docs/sdk/quickstart.md#web-page) shows the rest, and what a page has to know about keys and addresses.

## Upgrade from 0.1

The functions of 0.1 are all there, with the same parameters. These things are different:

- **Pair each browser once more.** The text that 0.1 made you keep does not work any more: the first request fails with `INVALID_PARAMS` and says so. With an invitation from `sei device pair --replace <device>`, the device keeps its name, rights and history.
- **The Space needs a relay.** A page always comes through the one that the Space names, and never connects directly. `web_origins` has no meaning for it. If the Space names no relay, the page contacts none, and gets `HOST_UNREACHABLE` with `details.reason` `no_relay`.
- **All tabs share one connection.** It is in a shared worker, the new file `hub.js`. The browser needs `SharedWorker`, which Chrome on Android has since version 148, and a page with `https://` or on `localhost`. Others get the reason `browser`.
- **Your content security policy must allow it:** `worker-src 'self'`, `script-src 'wasm-unsafe-eval'`, and the relay in `connect-src`, with `https://` and `wss://`.
- **Errors say more.** `details.reason` tells [why a Space was not reached](https://github.com/seidotdev/sei/blob/main/docs/sdk/quickstart.md#why-a-page-does-not-reach-its-space). A request that was on its way when the device was shut out fails with `DEVICE_REVOKED`.
- **`moved` is new.** It takes a link from `sei space link`, for a page that was away while its Space changed its relay or moved.
- **The package is larger:** about 0.96 MB to download. It was 0.16 MB.
