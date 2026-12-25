# @sei_dev/sdk

Use a [Sei](https://github.com/seidotdev/sei) Space from a web page: pair with it, make requests, and follow a Session while it works.

```ts
import { SeiClient, newKey, pair } from "@sei_dev/sdk";

// Once, with the link that `sei device pair --relay` prints. Keep the text it gives.
const space = await pair(invitation, { label: "My page" });
```

The [SDK Quickstart](https://github.com/seidotdev/sei/blob/main/docs/sdk/quickstart.md#web-page) shows the rest, and what a page has to know about keys and addresses.
