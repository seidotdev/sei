# sei-client

Use a [Sei](https://github.com/seidotdev/sei) Space from your own application: pair with it, make requests, and follow a Session while it works.

```bash
cargo add sei-client
```

The [SDK Quickstart](https://github.com/seidotdev/sei/blob/main/docs/sdk/quickstart.md#rust) shows how. It needs Rust 1.89 or newer. The other `sei-` crates are parts of this one and change with it, so do not depend on them alone. Only [`sei-plugin`](https://crates.io/crates/sei-plugin) is also there for itself: for plugins.
