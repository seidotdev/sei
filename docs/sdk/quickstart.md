# SDK Quickstart

Use a Space from your own application: pair with it, make requests, and follow a Session while it works. Every client library runs the same Rust code for pairing, encryption and the protocol, so they behave alike.

| Your application | Use | What it is |
|---|---|---|
| Rust | `sei-client` | A crate in this repository |
| Web page | `@sei_dev/sdk` | An npm package with WebAssembly, about 170 KB to download |
| Swift | `sei_client.swift` | Generated source and a library to link |
| Kotlin | `uniffi.sei_client` | Generated source and a library to load |
| Script in any language | [`sei --json`](../cli/commands.md) or [`sei mcp serve`](../cli/commands.md) | The command line, with JSON |

The packages are not in the public registries yet. [Build them](#build-the-packages) from a tag of this repository, and use the same version of Sei on both sides where you can.

## What each library does

- **Pair.** It answers an invitation from `sei device pair` with a key of its own. The invitation works once.
- **Make requests.** `call` sends a method with its parameters and gives the result. The methods and results are those that `sei --json` shows.
- **Follow a Session.** `follow` shows the history, then live text, until the Session has nothing more to do. It goes on by itself when the connection was lost. Nothing is shown twice and nothing is left out.
- **Find the Space again.** The Space tells its clients where it is. They also follow it when it [moves to another machine](../guide/security.md#restoring-or-copying-a-space).

A paired device has the rights that you gave it, whatever application uses it. `sei device revoke` ends them at once.

### Requests that change something

Give a request that changes something a key, from `newKey()` or `new_key()`. When the connection is lost before the answer comes, nobody knows if the change was made. With a key, the library asks again for up to 8 seconds, and Sei makes the change once. Without a key it does not ask again, and tells you so.

### Errors

An error from the Space has one of the protocol's codes, such as `SCOPE_FORBIDDEN` or `CARD_CLOSED`. Treat a code that you do not know as a refusal. After `DEVICE_REVOKED`, pair again.

### Panels of plugins

`plugin.panels` lists what [plugins have to show](../plugins/write.md#show-something). `plugin.panel` opens one, and gives each button a `button_id` and `changes`, which says whether it can change something. `plugin.press` presses it, with `fields` for what the user typed or chose.

- **If you do not know the `kind` of a part,** at any depth, show the `summary` and nothing else of the panel. Say that a newer version of your application shows more.
- **Draw all of it as text.** What a panel says comes from the plugin, and often from people outside.
- **Do not press a button later.** What the user typed can stay on the device while there is no connection. A press cannot: open the panel again and have the user press the new button. Use no key for `plugin.press`. When its answer is lost, open the panel to see what became of it.

### Versions

Sei understands the current protocol version and the one before it. When a client and a Space are too far apart, the connection is refused, and the message says which side to upgrade.

## Web page

```ts
import { SeiClient, newKey, pair } from "@sei_dev/sdk";

// Once, with the link that `sei device pair --relay` prints. Keep the text it gives.
const space = await pair(invitation, { label: "My page" });
localStorage.space = space;

const sei = new SeiClient(localStorage.space, {
  // The Space can be found elsewhere now.
  changed: (space) => (localStorage.space = space),
});

const [session] = await sei.call("session.list");
const target = session.session_id;
await sei.call("agent.send", { target, content: "Run the tests again" }, { key: newKey() });

for await (const seen of sei.follow(target)) {
  if (seen.type === "text") show(seen.block, seen.text, seen.replace);
  if (seen.type === "event") keep(seen.event, seen.block);
}
```

- **The text that `pair` gives holds a private key.** Whoever can read it can use the Space as this page. Keep it only on a site where you control every script.
- **Name the page's address.** A Space refuses web pages that connect to it directly, except those in `web_origins` in its [`config.toml`](../cli/commands.md#spaces--pairing). A page that comes through the relay needs no entry.
- **Use the relay for an `https` page.** Browsers do not let such a page connect to a plain address on your network.
- **If your bundler moves the file `core_bg.wasm`,** call `load(url)` with its new address first.

## Rust

```toml
[dependencies]
sei-client = { git = "https://github.com/seidotdev/sei", tag = "v0.1.0" }
```

```rust
use sei_client::{Client, DeviceKind, Seen};

// Once. The folder keeps the key, in a file that only you can read.
sei_client::pair(dir, invitation, "work", "My app", DeviceKind::Desktop).await?;

let sei = Client::new(dir, Some("work"));
let params = serde_json::json!({ "target": session, "content": "Run the tests again" });
sei.call("agent.send", params, Some(sei_client::new_key())).await?;

let following = sei.follow(session, None);
while let Some((seen, _cursor)) = following.next().await? {
    if let Seen::Text { text, .. } = seen {
        print!("{text}");
    }
}
```

`Client::new("~/.sei", None)`, with the full path, uses the Space on this machine. No pairing is needed there. It does not start Sei: use `sei daemon start`.

The library needs macOS, iOS, Linux or Android. It has no build for Windows yet.

## Swift and Kotlin

```swift
try await pair(dir: dir, link: invitation, name: "work", label: "My app", kind: .ios)

let sei = SeiClient(dir: dir, space: "work")
let params = #"{ "target": "\#(session)", "content": "Run the tests again" }"#
_ = try await sei.call(method: "agent.send", params: params, key: newKey())

let following = await sei.follow(session: session, cursor: nil)
while let seen = try await following.next() {
    if case .text(_, let text, _) = seen { print(text, terminator: "") }
}
```

`dir` is a folder of your application, such as Application Support. The key is in a file there, and not in the system's keychain. Parameters and results are JSON text. Kotlin has the same names, as `suspend` functions.

## Build the packages

```bash
scripts/pack-web.sh out                             # out/sei_dev-sdk-0.1.0.tgz
scripts/pack-native.sh out aarch64-apple-ios        # out/sei-client-0.1.0.tar.gz
```

Install the first one with `npm install ./sei_dev-sdk-0.1.0.tgz`. The second one has the Swift and Kotlin source, and a library for each Rust target you name.

## Not in the libraries yet

Terminals, and the full text of very large events, are only in the command line: `sei terminal` and `sei diary`.

## Scripts

```bash
sei agents --json
sei -p --project <project-id> --output-format json "Audit error handling in src/api"
```
