# Notices on Your Phone

A phone puts applications to sleep, so a Space cannot reach them directly. **`sei-push`** passes notices on to Apple and Google, which wake the phone. It is a program of its own and has nothing to do with the [relay](./relay.md).

It is off until you name a gateway. Sei has no public one yet, and never uses one that you did not name.

> The Sei apps for phones are planned. Until then, this page is for your own application and for whoever runs a gateway.

## What each side learns

| | Learns | Does not learn |
|---|---|---|
| The gateway | The phone's token, when a notice goes out, and the network address that it comes from | What a notice says, how long it is, or which Space, project or person it is about |
| Apple or Google | The same, and that it is for your application | The same |
| Your Space | A name for each registration | It does not keep the phone's token |

- **Sealed for one phone.** Each phone makes a key for notices alone. The key of its connection is not used, so the part of an application that shows notices never needs that one.
- **Signed by your Space.** The phone drops what anybody else sends.
- **Only with consent.** The gateway sends something secret to the phone first. Notices start once the phone gave that back to your Space over its own paired connection. Knowing the token of a phone is not enough to send to it.
- **One key for each registration.** The gateway cannot tell from the keys that two phones belong to one Space. If both connect from the same network address, it can guess so.

## When a notice goes out

The rules are those of [`sei mode`](./cli/commands.md#when-sei-interrupts-you): what cannot wait goes out at once, and if there is more than that, it comes as one. Unless you say that you are away, a phone only gets what cannot wait.

Sei looks once more just before each notice goes out. Nothing is sent if you answered the card meanwhile, or if the device was revoked, may not see that project any more, or stopped its notices. This also holds for notices that had to wait because the gateway did not answer.

With `sei daemon start --offline`, nothing goes to the gateway at all.

## Use a gateway

```toml
# <Space folder>/config.toml
[push]
gateway = "https://push.example.com"
```

Restart the daemon with `sei daemon stop`. Then each application asks for notices itself; nobody can do that for another device. `sei device list` shows which devices get them, and `sei device mute <id>` stops that. Revoking a device does too.

If the gateway cannot be reached at that moment, it is told later that this phone is over. Your Space sends nothing there in the meantime.

## Run a gateway

You need an HTTPS address, and your own account with Apple, with Google, or with both. The account has to be the one that your application is built with.

```toml
# sei-push.toml
listen = "127.0.0.1:8090"
state = "/var/lib/sei-push/state.db"

[apns]
endpoint = "https://api.push.apple.com"   # https://api.sandbox.push.apple.com for development builds
topic = "com.example.app"                 # the application's bundle ID
team_id = "ABCDE12345"
key_id = "ABC123DEFG"
key_file = "/etc/sei-push/apns.p8"

[fcm]
endpoint = "https://fcm.googleapis.com"
service_account_file = "/etc/sei-push/fcm.json"
```

```bash
cargo build --release -p sei-push
./target/release/sei-push --config sei-push.toml
```

- **HTTPS comes from a proxy** such as Caddy or Nginx, on the same machine. `sei-push` itself speaks plain HTTP. It takes each visitor's address from the proxy's `X-Forwarded-For`, and ignores that header from anywhere else.
- **The key files must be closed to other users of the machine,** or it does not start. It makes the state file itself, for its own user alone: that file holds the tokens of all phones.
- **`GET /healthz`** answers while it runs.
- **Its log names nobody:** no token, no registration, no address and no content.

| Limit | |
|---|---|
| Time to confirm a registration | 5 minutes, 5 tries, once |
| Registrations for one phone | 10 at once, then 10 in an hour |
| Registrations from one address | 30 at once, then 30 in an hour |
| Notices for one registration | 20 at once, then 20 in 5 minutes |
| Requests from one address | 240 a minute |
| A registration that nobody uses | Ends after 180 days |

A token is erased as soon as its registration ends, or when Apple or Google say that the phone is gone.

## For an application

1. Make a key once with `newPushKey()`. Keep the private half where the part that shows notices can read it: on iOS a keychain group that the application shares with its notification service extension. Send the public half only.
2. Get the token from Apple or Google.
3. Call `push.register` with `provider` (`apns` or `fcm`), `token` and `push_key`. Keep `registration` and `space_key` of the answer beside the private key.
4. A silent message comes in with `challenge` and `registration`. Call `push.confirm` with that `challenge`.
5. Call `push.register` again whenever the token or the key changes, or when `push.status` does not show the registration as `active`. The one before ends.

These calls go over the connection of the paired device, and a device only speaks for itself. They need the [right](./cli/commands.md#rights-of-a-device) `workspace.read`. A notice tells a device only what it could list itself.

| | Apple | Google |
|---|---|---|
| Where Sei's part is | `sei` in the payload | `data` of the message |
| `challenge`, `registration` | Silent (`content-available`) | High priority, no `notification` |
| `sealed`, `registration` | An alert with `mutable-content`. It says only `Something needs you`, which stays if the extension cannot open it | High priority, no `notification` |

```swift
let text = try openNotice(privateKey: key, spaceKey: spaceKey,
                          registration: registration, sealed: sealed)
```

In Rust that is `sei_client::push::open`. The answer is JSON: `seq`, `at` in milliseconds, and in `notice` the same that [`feed.watch`](./sdk/operations.md) tells. Long titles are cut. **Drop a notice whose `seq` is not above the last one's,** since whoever carries it could send it again. If an answer gets lost on the way, the same card can come twice, with another `seq`.

A notice decides nothing. Load the card from your Space before you show buttons for it.

### Without a library of ours

`sealed` is base64 of HPKE ([RFC 9180](https://www.rfc-editor.org/rfc/rfc9180)) in base mode with X25519, HKDF-SHA256 and ChaCha20-Poly1305. `info` is `sei-push-v1` and the associated data is the registration. The first 32 bytes are the encapsulated key. Inside are always 2048 bytes:

| Bytes | |
|---|---|
| 64 | The Space's Ed25519 signature |
| 2 | The length of the text, big-endian |
| | The text, then zeros |

The signature is over `sei-push-notice-v1`, a zero byte, your public push key, the registration, a zero byte and the text. [`conformance/push-1.0/example.txt`](../conformance/push-1.0/example.txt) has an example with its keys.
