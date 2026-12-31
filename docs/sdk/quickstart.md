# SDK Quickstart

Use a Space from your own application: pair with it, make requests, and follow a Session while it works. Every client library runs the same Rust code for pairing, encryption and the protocol, so they behave alike.

| Your application | Use | What it is |
|---|---|---|
| Rust | [`sei-client`](https://crates.io/crates/sei-client) | A crate |
| Web page | [`@sei_dev/sdk`](https://www.npmjs.com/package/@sei_dev/sdk) | An npm package with WebAssembly, about 0.96 MB to download |
| Swift | `sei_client.swift` | Generated source and a library to link |
| Kotlin | `uniffi.sei_client` | Generated source and a library to load |
| Any client for AG-UI 1.0 | [`POST /ag-ui`](#clients-for-ag-ui) | A standard protocol that needs no Sei library |
| Script in any language | [`sei --json`](../cli/commands.md) or [`sei mcp serve`](../cli/commands.md) | The command line, with JSON |

The library for Swift and Kotlin is not in a public registry yet: [build it](#build-the-packages) from this repository. Use the same version of Sei on both sides where you can.

## What each library does

- **Pair.** It answers an invitation from `sei device pair` with a key of its own. The invitation works once.
- **Make requests.** `call` sends a method with its parameters and gives the result. The methods and results are those that `sei --json` shows.
- **Follow a Session.** `follow` shows the history, then live text, until the Session has nothing more to do. It goes on by itself when the connection was lost, and ends with the reason when the Space or its relay does not let this device in. Nothing is shown twice and nothing is left out.
- **Find the Space again.** The Space tells its clients where it is. They also follow it when it [moves to another machine](../guide/security.md#restoring-or-copying-a-space).

A paired device has the rights that you gave it, whatever application uses it. `sei device revoke` ends them at once.

### Requests that change something

Give a request that changes something a key, from `newKey()` or `new_key()`. When the connection is lost before the answer comes, nobody knows if the change was made. With a key, the library asks again for up to 8 seconds, and Sei makes the change once. Without a key it does not ask again, and tells you so.

### Errors

An error from the Space has one of the protocol's codes, such as `SCOPE_FORBIDDEN` or `CARD_CLOSED`. Treat a code that you do not know as a refusal. After `DEVICE_REVOKED`, pair again.

When a device loses a right or is revoked, all its connections end at once, so a request that was on its way can fail with `HOST_UNREACHABLE`. Ask once more: the next answer says what the device may still do.

### Panels of plugins

`plugin.panels` lists what [plugins have to show](../plugins/write.md#show-something). `plugin.panel` opens one, and gives each button a `button_id` and `changes`, which says whether it can change something. `plugin.press` presses it, with `fields` for what the user typed or chose.

- **If you do not know the `kind` of a part,** at any depth, show the `summary` and nothing else of the panel. Say that a newer version of your application shows more.
- **Draw all of it as text.** What a panel says comes from the plugin, and often from people outside.
- **Do not press a button later.** What the user typed can stay on the device while there is no connection. A press cannot: open the panel again and have the user press the new button. Use no key for `plugin.press`. When its answer is lost, open the panel to see what became of it.

### Versions

The current protocol version is 2, and Sei takes no earlier one: before it, a Session had the ID of its agent. When a client and a Space are too far apart, the connection is refused, and the message says which side to upgrade.

## Web page

```bash
npm install @sei_dev/sdk
```

```ts
import { SeiClient, newKey, pair } from "@sei_dev/sdk";

// Once, with the link that `sei device pair` prints. Keep the text it gives.
const space = await pair(invitation, { label: "My page" });
localStorage.space = space;

const sei = new SeiClient(localStorage.space, {
  // The Space can be found elsewhere now.
  changed: (space) => (localStorage.space = space),
});

// A Bot by its name, or a Session by its ID from `session.list`.
const target = "@sei";
await sei.call("agent.send", { target, content: "Run the tests again" }, { key: newKey() });

for await (const seen of sei.follow(target)) {
  if (seen.type === "text") show(seen.block, seen.text, seen.replace);
  if (seen.type === "event") keep(seen.event, seen.block);
}
```

- **The text that `pair` gives holds a private key.** Whoever can read it can use the Space as this page. Keep it only on a site where you control every script.
- **The Space needs a [relay](../relay.md).** A browser cannot connect to a computer directly. The page contacts only the relay that the link or the Space names. The relay can read nothing of what it passes on.
- **All tabs share one connection,** in a shared worker. The browser needs `SharedWorker`, which Chrome on Android has since version 148, and your page needs `https://` or `localhost`.
- **A content security policy** needs `worker-src 'self'`, `script-src 'self' 'wasm-unsafe-eval'`, and `connect-src` with the relay, such as `https://relay.example wss://relay.example`.
- **Keep the relay's address out of your logs.** A browser cannot send headers there, so the address contains what lets this device use the relay. It is no key, and opens nothing in the Space.
- **If your bundler moves the file `core_bg.wasm`,** call `load(url)` with its new address first.
- **In Node 22 or newer,** give it the file: `await load(await readFile(new URL(import.meta.resolve("@sei_dev/sdk/core.wasm"))))`.
- **If the Space went elsewhere while your page was away,** ask for a link from `sei space link` and keep what `await moved(localStorage.space, link)` gives. The device stays the same.

### Why a page does not reach its Space

`HOST_UNREACHABLE` comes with a reason in `details.reason`, if that is known. `passes` says if trying again can help without anybody doing something first.

| `reason` | What happened | `passes` |
|---|---|---|
| `space_offline` | The relay answers, and the Space's computer does not: it is off, or has no connection | yes |
| `relay_unreachable` | The relay does not answer | yes |
| `lost` | The connection ended | yes |
| `relay_refused` | The relay does not let this device in. The message has its reason | no |
| `link_expired` | The link is older than 5 minutes. If a new one fails too, the clock of the Space's computer is wrong | no |
| `no_relay` | The Space uses no relay, so no page can reach it | no |
| `browser` | This browser cannot share a connection between tabs | no |

Three more are answers of the Space itself. `UNAUTHORIZED` means that the invitation was used, ended or was never valid. `DEVICE_REVOKED` means that this device was shut out. `FINGERPRINT_MISMATCH` means that something else answered in place of the Space.

## Rust

You need Rust 1.91 or newer.

```bash
cargo add sei-client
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

If the Space went to another relay or machine while your application was away, let the user open a link from `sei space link` and give it to `find_again(dir, link)`. The device stays the same, and needs no new pairing.

If the user asks to try again, call `sei.retry()`. It looks for the Space at the official relay too, once, and remembers what it finds: the owner may have signed in there meanwhile. Never call it by yourself. A device that nobody asked goes to no relay that its Space did not name.

### Several Spaces

One application can be paired with several Spaces, such as one on Windows and one in the Linux on it. Each has its own `Client`, with its own connections: when one Space stops, the others go on.

```rust
for space in sei_client::spaces(dir)? {
    println!("{} is {:?}", space.name, space.space_id);
}

let (windows, linux) = (Client::new(dir, Some("windows")), Client::new(dir, Some("linux")));
let (one, two) = tokio::join!(
    windows.call("project.list", serde_json::json!({}), None),
    linux.call("project.list", serde_json::json!({}), None),
);
```

- **Show the user where something is.** Both Spaces can have a project of the same name and a Bot called `@sei`.
- **Keep the `space_id`** with a draft, a link or anything else that belongs to a Space, not only the name. It needs no connection. It is what that Space says of itself, so it tells your own Spaces apart but proves nothing.
- **A `Client` stays with one pairing.** If the user forgets a Space and gives its name to another one, a `Client` that was used before fails with `CONFLICT`, and nothing goes to the new Space. Make a new `Client` then.
- **An address proves nothing.** If another Space answers at a known address, such as after Linux was installed anew, the connection fails. Pair with that one if you want it.

#### Revoke a device in several Spaces

A lost phone has to be revoked in each Space that knows it. Let the user choose the Spaces and the device in each: it has another ID everywhere, and two devices can have the same name. Then ask each Space, and show each answer:

```rust
match windows.revoke(&device_id, "phone").await? {
    Revoked::Yes => println!("shut out"),
    Revoked::Refused { why } => println!("still gets in: {why}"),
    Revoked::Unknown { why } => println!("may still get in: {why}"),
}
```

- **Only `Yes` means that it is done**, and only in that Space. Its connections have ended there and it cannot come back. Do not say that the phone is revoked as long as one of the Spaces did not say so.
- **What is not done is kept.** `revoking(dir)` lists it, also after your application was restarted. Show it, and call `revoke` again when the user asks to. That is safe even if the first request arrived. `give_up` takes it off the list, and the device keeps its access.
- **A Space that is off cannot be told.** The device gets in as soon as that Space runs again. If your application starts that Space itself, use `sei daemon start --revoke <device-id>`, which does it before any device can connect. Do not start a Space only for this without asking the user.
- **It needs the right `access.manage`** in each of these Spaces.

`Client::new("~/.sei", None)`, with the full path, uses the Space on this machine. No pairing is needed there. It does not start Sei: use `sei daemon start`.

The library works on macOS, iOS, Linux, Android and Windows. On Windows, a Space runs in WSL 2 or on another machine, and your application pairs with it.

### Windows

To use the Space of this computer, your application starts it [in WSL 2](../getting-started/install.md#windows) and pairs with it once:

```powershell
wsl.exe --shell-type login -- sei daemon start --hold        # keep this running, one is enough for all windows
wsl.exe --shell-type login -- sei device pair --json --allow workspace.read,workspace.write,gate.approve
```

`--shell-type login` finds what you installed in your home folder, such as `sei` and your coding CLIs.

Take `link` from the answer of the second one and give it to `pair`. It works once, for 5 minutes. Then connect with `Client::new(dir, Some("name"))`, as to any other Space.

- **Ask for the [rights](../cli/commands.md#rights-of-a-device) that you need.** Coming from the same computer gives a device none: Windows and Linux are kept apart here, and the connection is encrypted and authenticated as any other.
- **Let Sei make the `dir`.** The key of this device is in it, so a new folder lets in nobody but this user and Windows itself, also on another disk such as `D:`. A folder that is already there stays as it is, and Sei does not notice if other users can read it. One in the user's own folder, such as in `%LOCALAPPDATA%`, is safe in both cases.
- **Closing your application leaves Sei running.** Start `--hold` so that it outlives your windows. Every window, and every other application, uses the same Space.
- **For a new version,** install it in Linux and run `wsl.exe --shell-type login -- sei daemon upgrade`. Only one of the two versions ever writes. `--hold` goes on.
- **Never open the files of a Space from Windows,** such as through `\\wsl.localhost`. Windows does not see the locks on them.
- **The Space is not found after WSL started again?** Linux may have another address then. Give a new link from `sei space link` to `find_again`. A pairing never connects to the wrong program, because the Space has to prove its key.

### Pages of a service

A workspace can start services from the project's approved configuration, such as a development server. `workspace.previews` lists those that run and have a `previewUrl`. On another device, the library brings such a page to you:

```rust
let page = sei.preview("wks_…", 5173).await?;
println!("http://127.0.0.1:{}", page.port());
```

In Swift and Kotlin, `preview(workspace:port:)` gives the same. The connection goes through the encrypted one to the Space.

- **It lasts as long as you keep `page`.** Until then, every program on this device can open it.
- **It takes the right `terminal.write`** for the project, because nobody knows what the page lets you do.
- **Web applications cannot do this:** a browser gives them no port to listen on.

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

`dir` is a folder of your application, such as Application Support. The key is in a file there that only its owner can read.

**To keep the key in the system's keychain**, write a `SeiVault` with `load` and `save`, which keep one text. Then use `SeiKept(vault: yours)` instead of the folder: it has `pair`, and `client(space:)` gives you the `SeiClient`. In Rust these are `Vault` and `Kept`.

**Call `networkChange()` when the phone changes networks or your application comes back to the front.** The system tells only your application about that. Without the call, a connection finds the better way late, or breaks.

`spaces(dir:)` gives the name and `spaceId` of [every Space](#several-spaces) that is paired, and so does `spaces()` of a `SeiKept`.

`findAgain(dir:link:)` takes over a new address of the Space, from a link that `sei space link` prints. `retry()` of a `SeiClient` looks for the Space at the official relay once. Call it only when the user asks to try again.

Parameters and results are JSON text. Kotlin has the same names, as `suspend` functions.

## Clients for AG-UI

[AG-UI](https://docs.ag-ui.com) is an open protocol between an agent and an application. A Space speaks version 1.0 of it, so an existing client can talk with your Bots. No Sei library is needed.

A Space takes these requests on its own socket, `daemon.sock` in the Space directory, which only you can open:

```bash
curl --unix-socket ~/.sei/daemon.sock http://sei/ag-ui/capabilities
curl --unix-socket ~/.sei/daemon.sock http://sei/ag-ui -H 'Content-Type: application/json' -d '{
  "threadId": "@sei", "runId": "run-1", "protocolVersion": "1.0",
  "messages": [{ "id": "m1", "role": "user", "content": "What is still open?" }] }'
```

- **`threadId` says who you talk with:** a Bot by its name, such as `@sei`, or the ID of a Bot or a Session. Any other text is a conversation with `@sei`.
- **Send the history as your client does.** Sei takes the new messages of the user from the end of it. It knows a message by its `id` within the thread, so the same message is never asked twice. If you lost the answer, send the request again and you get that answer. Use a new `id` for other words.
- **Name the version you speak** in `protocolVersion`. `interactions` in `/ag-ui/capabilities` lists those that this Space speaks now. You get that version, or another one with the same first number. Without a version you get the default one.
- **Limits:** a request holds 4 MiB at most, nested up to 120 levels deep.
- **When your client disconnects,** only the watching ends. The Bot works on.
- **Texts, images and documents** can be parts of a message if their data is in it. A part that is only an address is left out. The tools of your application go to [an agent somewhere else](#tools-of-your-application) only. The event `dev.sei.warnings` names what was left out.

A request that is not valid, or that you may not make, gets an HTTP status and starts nothing. The body says why, as `{"error": {"code": "SCOPE_FORBIDDEN", "message": "…", "retryable": false}}`. Once the answer has begun, a failure is a `RUN_ERROR` event. Success is only what ends with `RUN_FINISHED` and its outcome: an answer that stops without one was cut off. `runAgent()` of `@ag-ui/client` does not throw in either case, so use its `onRunErrorEvent` and check that `onRunFinishedEvent` came.

### Operations of Sei

The same address does what the libraries do with `call`. Use a thread whose name starts with `system:`, no messages, and name the operation in `forwardedProps.sei`:

```json
{ "threadId": "system:projects", "runId": "run-2", "messages": [],
  "forwardedProps": { "sei": { "version": "1.0", "kind": "query", "operation": "project.list", "arguments": {} } } }
```

The answer is a stream of server-sent events, as for a message:

```text
data: {"type":"RUN_STARTED","threadId":"system:projects","runId":"run-2"}

data: {"type":"RUN_FINISHED","threadId":"system:projects","runId":"run-2","outcome":{"type":"success"},"result":[{"project_id":"prj_…","path":"/home/ann/garden"}]}
```

A command has its `operationId` next to `operation`:

```json
{ "sei": { "version": "1.0", "kind": "command", "operation": "project.register", "operationId": "3f0c…",
    "arguments": { "path": "/home/ann/garden" } } }
```

`/ag-ui/capabilities` lists the operations that you may use, by kind, in `custom.sei`:

```json
{ "custom": { "sei": { "versions": ["1.0"], "interactions": [{ "protocol": "ag-ui", "version": "1.0", "panels": ["a2ui@1.0"] }],
    "query": ["project.list"], "command": ["project.register"], "observe": ["watch"], "device": "dev_…" } } }
```

Look there first: an operation that this Space does not know, or a version that it does not speak, is refused with `INVALID_PARAMS`, as wrong arguments are. `device` is the ID of your own device. [Operations](operations.md) has all of them with their arguments, which are those of `call`.

| `kind` | What it does | Where the answer is |
|---|---|---|
| `query` | Reads something, and changes nothing | `result` of `RUN_FINISHED` |
| `command` | Changes something, once for each `operationId`. Send the same one again when you lost the answer | `result` of `RUN_FINISHED` |
| `observe` | Tells what happens until you disconnect. `session.attach` ends by itself if nothing is under way, and `agent.ask` answers a private question in `result` | `CUSTOM` events with names that start with `dev.sei.`. `session.follow` gives the events of a conversation |

No model has a part in a query, in a command or in watching. Sei refuses an operation that it does not know, and never treats it as something you said.

**Commands.** Sei keeps the answer to an `operationId` with its database, so a restart changes nothing. The same ID with another operation or other arguments is refused with `409`. If Sei was killed while it carried a command out, sending it again either gives its answer, does it for the first time, or says that nobody knows how far it came. Then look at how things stand, and use a new ID if it still has to be done.

**Watch many things over one connection.** The operation `watch` takes a list of up to 256 `resources`, each with the `operation` `feed.watch`, `session.attach` or [`panel.open`](#panels) and its `arguments`:

```json
{ "kind": "observe", "operation": "watch", "version": "1.0", "arguments": { "resources": [
    { "operation": "feed.watch", "arguments": { "cards": true } },
    { "operation": "session.attach", "arguments": { "target": "@sei" } } ] } }
```

The `resource` in the value of each event is the place in your list, from `0`. `dev.sei.resource.ended` says that one of them ended and why; the others go on. To go on where you were, give each one the last `cursor` that you got for it. `dev.sei.stream.reset` says that its history changed and comes from the start again.

**Show what waits for the user.** `feed.watch` with `"cards": true` gives all cards as `feed.list` does, in `dev.sei.feed.cards`: now, and each time that they changed.

**Show a Session as a conversation.** The operation `session.follow` with a `target` gives what was said as one `MESSAGES_SNAPSHOT`, and then the same text and tool events as a turn of your own. What the Bot says has the same `id` in both, so your client shows it once. What the user said has the ID there that `result.input` of its run gave, and not the one that your client made up. `dev.sei.reached` has a `cursor` and an `input`: send both to go on from there instead of from the start.

### Panels

A panel is something to read, fields to fill in and buttons, which your client draws with its own parts. Sei describes it in [A2UI](https://a2ui.org) 1.0. The operation `panel.open` shows one:

| `arguments` | What it shows |
|---|---|
| `plugin_id` and `panel` | [What a plugin has to show](../plugins/write.md#show-something). `plugin.panels` lists them |
| `from` and `to` | What changed between two checkpoints, without the secrets that Sei knows. Without `to`, up to now |
| `gate_id` | What waits for an approval. It only shows it: nothing in a panel approves anything |
| `panel_id` | One that you were shown before, by its `instanceId` |

Say what your client can draw, next to the operation:

```json
{ "sei": { "version": "1.0", "kind": "query", "operation": "panel.open",
    "arguments": { "plugin_id": "plg_…", "panel": "ci.board" },
    "a2ui": { "a2uiRendererCapabilities": { "1.0": { "supportedCatalogIds": [
      "https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json" ] } } } } }
```

The panel comes as an `ACTIVITY_SNAPSHOT`. Its `content` has the messages of A2UI in `a2ui_operations`, and in `sei` the `instanceId`, the `revision`, who made it (`source`) and a `summary`.

- **Show the `source` outside of the panel.** Whoever made the panel has no say in that.
- **If Sei cannot describe it for your client,** the type is `sei-summary` and there is only the `summary`. Draw that as text.
- **Send what the user did** in a request without messages: `{ "sei": { "version": "1.0", "a2ui": { "instanceId": "…", "revision": 3, "message": { … } } } }`, where `message` is the `action` of A2UI as your client made it, as below. Use the `threadId` of the conversation that the panel is from, or any one that starts with `system:`. It counts once, for all devices. If the panel has changed since, you get `409`: open it again and let the user look.

   ```json
   { "version": "1.0", "action": { "name": "send", "surfaceId": "…", "sourceComponentId": "ok",
       "timestamp": "2026-12-24T06:25:00Z", "context": { "branch": "dev" } } }
   ```
- **There are two catalogs.** The basic one of A2UI has all that plugins need. With `https://sei.dev/a2ui/catalogs/v1/catalog.json` your client can draw a diff and an approval in its own way. It is in `conformance/a2ui-1.0/catalog-1.json`, and nothing has to be loaded from that address.
- **Test your client** with the cases in `conformance/a2ui-1.0`.

**Keep what the user fills in.** Sei keeps it for all devices of the user until it is sent, also over a restart. No agent and no plugin gets it by that.

1. **Watch the panel.** Give `watch` a resource `panel.open` with the `panel_id`. You get the panel again each time that something was filled in or whoever made it changed it, with everything in its data. `sei.draft` has the `id` and the `revision` of what was filled in.
2. **Send each change** with the command `panel.edit`, at once or when the device is online again:

   ```json
   { "panel_id": "pnl_…", "draft_id": "dft_…",
     "changes": [ { "path": "/branch", "was": "main", "value": "dev" } ] }
   ```

   `was` is what your client had there before; leave it out if there was nothing. Leave out `value` to take something away. If there is no draft yet, name the `revision` of the panel instead of a `draft_id`. Send a list as a whole. A request that comes again with the same `operationId` counts once.
3. **Let the user settle conflicts.** If something else is there than your `was`, Sei keeps both: what is there stays, and yours comes in `sei.draft.conflicts` with an `id`, the `path` and the `other` value. Show both. Then send a `panel.edit` with the `id` in `settles`, and a change if the other value is to count. Before that, nothing in the panel can be sent.
4. **Name what you show when the user presses something:** `"draft": { "id": "…", "revision": 4 }` next to `revision` and `message`. If anything was filled in since, you get `409`: show the panel again.

Once it was sent or cleared, a draft is over. Sei then refuses edits that still name it, so nothing comes back by itself. Keep them on the device and let the user copy them. `panel.clear` takes out what was filled in, and `panel.draft` gives all of it as JSON, also when the panel is over or nothing can draw it any more. A device that may only read gets the panel without what was filled in. The cases in `conformance/drafts-1.0` say what becomes of changes that meet.

**An agent somewhere else may want all of it with every message** (`sendDataModel`). The panel then has `sei.wants`, with who gets it (`to`) and whether that is `allowed`.

- Show that next to the panel and next to the field for the message, and that it takes along what was not sent yet.
- Until the user allows it, Sei refuses every message to this agent. `panel.allow` takes `target`, `panel_id`, `allow` and the same `to` that you showed. It has to be allowed again if the agent wants more places, or if somebody else gets it.
- Send the data of these panels as you show them, in `a2uiRendererDataModel` next to `a2uiRendererCapabilities`. If that is not what Sei has, you get `409` and nothing goes out.
- `panel.close` closes the panel. The agent then gets nothing of it.

**A panel stays in the version of A2UI in which it was first shown.** `panel.move` has a panel of a plugin described in another one (`to`, such as `a2ui@1.0`), if all of its data comes out the same. What was filled in stays, and buttons that were shown before do nothing any more.

[An agent somewhere else](../cli/commands.md#bots-that-run-somewhere-else) can make panels too. They come with the turn that made them, and with `session.follow`, which first shows those that are open.

### Tools of your application

An agent that [runs somewhere else](../cli/commands.md#bots-that-run-somewhere-else) can use tools that your application has, and ask the user something. Sei passes that on and does none of it itself. Other Bots do not get these tools, and `dev.sei.warnings` says so.

Offer the tools with each message, in `tools`, as AG-UI has them. What AG-UI has no field for stands in `metadata.sei`:

```json
{ "name": "add_event", "description": "Add an event to the calendar", "parameters": { "type": "object" },
  "metadata": { "sei": { "effect": "write", "version": "2", "account": "ann@example.com", "target": "Work", "group": "calendar" } } }
```

| Field | What it says |
|---|---|
| `effect` | `read` if the tool changes nothing. Without it, Sei takes the tool for one that may change anything |
| `account`, `target`, `version` | For whom and where it does something, and which version of it |
| `group` | Another device with the same group may take a call over, if all other fields and the description are the same too |

With `"tools": { "readOnly": true }` in `forwardedProps.sei`, only tools with the effect `read` go along.

1. **Use a tool only for a `TOOL_CALL_START` whose ID is in `pendingToolCallIds`** of the end of the run. Sei tells it after the agent is done, so its input is final. The call is now for this device alone: it is never handed out again, also if your application stops. Write down its ID before you begin. If the run ended with a question too, AG-UI has no such field, and the IDs are in `result.pendingToolCallIds` of the event `RUN_FINISHED`. `runAgent()` of `@ag-ui/client` does not give them then, so read them in `onRunFinishedEvent`. After a crash, `tool.list` shows the calls that are for your device, with `state` `sending` and your ID in `by`.
2. **Send what it gave** as a message with the role `tool` and that `toolCallId`, in the next run. Put why it did not work in `error`. Pictures and documents can be parts of it if their data is in it.
3. **Answer questions in `resume`.** The run then ended with the outcome `interrupt`. Each question can be answered from another device, with the right to approve. `@ag-ui/client` then still keeps it and refuses to go on: empty its `pendingInterrupts` before the next run.
4. **The agent goes on once it has all answers.** Until then a run with answers ends with a `result` that has the calls still `waiting` and why. A new message of the user waits too, its run stays open, and it then goes along with the answers. If you lost the reply to an answer, send the answer again: you get what the agent said to it.

If your application does not know whether something was done, say so with the command `tool.answer` and the status `unknown`. It stays open until the user says what happened. Do not do it again: Sei refuses an equal call as long as nobody knows the end of the first one.

| Operation | What it does |
|---|---|
| `tool.list` with `target` | What the agent of this Bot waits for |
| `tool.take` with `call_id`, and `tool` with your own description of it | Take a call for this device that nobody has yet |
| `tool.answer` with `call_id`, `status` and `content` or `error` | `status` is `done`, `failed`, `refused` or `unknown` |
| `tool.allow` with `call_id` and `device_id` | Let a device take over a tool of the same group, or use one that changes something without the right to approve |
| `tool.settle` with `call_id` and `done` | The user says whether a call was done that never got its answer |

### Terminals and files

**See a terminal** that is open in a project, with the observation `surface.follow` and its `surface_id`. `surface.list` shows them. A device needs the right `terminal.read`.

- **`dev.sei.surface.attached`** comes first. Its `input` is what you type with, or `null` if you may only watch.
- **`dev.sei.surface.output`** has the bytes in `data`, in Base64, and counts them up in `seq`. With `redraw`, clear your screen first: the bytes draw all of it again. That is how it starts, and how it goes on if you read too slowly to get everything. With `cols` and `rows` instead, somebody made the window another size.
- **The end of the run** says how the terminal ended. If the run is cut off without an end, the terminal may still be open.

**Type** with the command `surface.input`. It takes the rights `terminal.write` and `workspace.write` for the whole Space, as [on the command line](../cli/commands.md#rights-of-a-device).

```json
{ "surface_id": "srf_…", "generation": "<input of surface.attached>", "seq": 1, "data": "bHMK" }
```

- **Number each input**, from `1`. Sei types each number once and in that order, also if they arrive twice or in another order. You can send the next one before the last one is answered.
- **Send the same one again** if you got no answer, with the same number and the same bytes. Join keys that are typed while an answer is on its way into one input: that is faster over a slow network.
- **`409` says that it was not typed**, or that nobody knows how much of it was. Then look at the screen first.
- **What you type belongs to the view you typed it in.** When you follow the terminal again you get a new `input`, and the old one types nothing any more.

**Read a file.** The query `file.open` opens the full content of an event, with the same `session_id` and `event_id` as in [`sei diary`](../cli/commands.md). With `attachment` it opens a file that went with that message, counted from `0`. It answers with a `resource_id`, `byte_length` and `sha256`. Then get it, all at once or in parts:

```bash
curl --unix-socket ~/.sei/daemon.sock http://sei/resources/<resource_id> -H 'Range: bytes=1048576-'
```

**Look into a workspace** with the query `workspace.list_files`, its `workspace_id` and a `path` below its folder, or none for the folder itself. `workspace.open_file` opens a file there, and you get it as above.

- **You see the files as they are now.** If one changes while you read it, the next request gets `409`: open it again. In a workspace on another machine, you see them as they were when its last turn ended.
- **What Git ignores is not shown,** because that is where keys are kept. In a folder without Git you see everything.
- **Known secrets of the project are cut out of a text.** A file that is no text and has one in it is refused.
- **Links are listed but never followed,** and a file may have 8 MB.

**Send a file**, to attach it to a message. The [same kinds and sizes](../cli/commands.md#files-with-a-message) are taken as on the command line:

1. `file.start` with `name`, `byte_length` and the `sha256` of all of it gives a `resource_id`.
2. `PUT /resources/<resource_id>` sends a piece of at most 4 MiB, with `Content-Range: bytes 0-4194303/<byte_length>`. After a lost connection, the query `file.status` says how much is there, and you go on from that byte.
3. `file.commit` checks that it is the file you announced, and gives the `upload` that goes into `attach` of `agent.send`. `file.cancel` drops it.

```json
{ "target": "@sei", "content": "What is wrong here?", "attach": [{ "upload": "upl_…" }] }
```

- **A picture is kept as a smaller PNG or JPEG,** so it is another file than yours. Compare what you get back with the `sha256` of `file.open`.
- **You can send up to 20 MB.** A text with more than 256 KB is refused by `file.commit`, so check that before you send it.
- **To open it again** you need the `event_id` of the message. `session.follow` tells it as the `id` of what the user said.

A `resource_id` works for ten minutes, and only for the device that got it. Sei checks its rights again while the file is on its way. If it loses them, the answer is cut off before `Content-Length` is reached, so check the length or the `sha256`.

**Stop everything.** The command `estop.trigger` with `"wait": false` answers as soon as the [emergency stop](../cli/commands.md#emergency-stop) is in force. Use it with an `operationId`, and send it again until you have an answer.

1. **Watch it.** The query `estop.status` has the `state` of each turn that ran: `stopped`, `frozen` (it did not answer and was suspended), `unconfirmed` (not known to be still yet), or `unknown` (nobody knows how it ended, which stays so for an agent somewhere else).
2. **End the stop** with `estop.release`, and with the `at` that you showed the user. The device needs the right `access.manage`.
3. **Let the conversations go on.** A Bot or a Session that was stopped keeps new messages and answers `QUEUE_PAUSED`. Do not send them again with a new `id`, or it is asked twice. `agent.queue_list` with its `target` shows all that waits, and `needs_review` marks the message that was cut off. Show all of that to the user: `agent.queue_resume` with `target`, and the `queue_item_id` of the marked one in `reviewed`, sends on everything that waits. With `"discard": true` it drops it instead.

A device can observe and transfer 8 things at once. The next one gets `RATE_LIMITED`. Use `watch` for more. Commands do not count, so there is always room for a stop. The libraries give each request that is on its way a connection of its own, so a big file does not hold back a key or a stop.

### From another machine

Pair your application with the library for a [web page](#web-page) or for [Rust](#rust), Swift and Kotlin. Then let your AG-UI client send its requests through it. They go over the same verified connection as everything else, also through a relay, which can read none of it. The host in the address does not matter.

```ts
const sei = new SeiClient(localStorage.space, { changed: (space) => (localStorage.space = space) });
const answer = await sei.fetch("/ag-ui", { method: "POST", headers, body }); // or give `sei.fetch` to your client
```

```rust
let answer = sei.http(http::Request::post("/ag-ui").header("content-type", "application/json").body(input)?).await?;
```

```swift
let answer = try await sei.http(method: "POST", path: "/ag-ui", headers: ["Content-Type": "application/json"], body: input)
while let piece = try await answer.next() { read(piece) }
```

A request is sent once. If its connection is lost, send the same one again, with the same message `id` or `operationId`.

The device can do what it was [given](../cli/commands.md#rights-of-a-device), and `/ag-ui/capabilities` lists only that. When its rights change, its answers are cut off, and it can connect again at once.

Without pairing, a machine on your network gets no answer to any of this. There is no way around the verified connection.

### Talk with an agent somewhere else

It works the other way round too: a Bot can stand for an agent that runs on another server and speaks AG-UI 1.0. See [Bots that run somewhere else](../cli/commands.md#bots-that-run-somewhere-else).

## Build the packages

```bash
scripts/pack-web.sh out                             # out/sei_dev-sdk-0.2.0.tgz
scripts/pack-native.sh out aarch64-apple-ios        # out/sei-client-0.2.0.tar.gz
```

Install the first one with `npm install ./sei_dev-sdk-0.2.0.tgz`, to try a change of your own. The second one has the Swift and Kotlin source, and a library for each Rust target you name.

## A whole application

[`examples/web`](../../examples/web) does everything on this page with one user and two devices, in plain JavaScript: pairing, Bots, messages, approvals, panels, tools, terminals, files, an emergency stop and shutting a device out. `scripts/check-example.sh` runs it with a real daemon and test agents.

## Not in the libraries yet

There are no functions of their own for terminals, files and panels. Use them with `http` (`fetch` in a web page), as [above](#terminals-and-files).

## Scripts

```bash
sei agents --json
sei -p --project <project-id> --output-format json "Audit error handling in src/api"
```
