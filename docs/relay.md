# Relay

**Sei Relay** lets your phone, laptop, and remote Workers reach your `sei daemon` from any network — without opening firewall ports or setting up a VPN. Use the free official one, or run your own, which needs no account.

---

## How Relay Works (Automatic `LAN → Tailscale → Relay` Selection)

You never have to manually switch network modes or type IP addresses. Whenever a paired device connects to a `sei daemon`, Sei tries the addresses that the daemon gave it, all at once, and uses the best path that works:

1. **Local network (`LAN` — highest priority)** — When your device and `sei daemon` are on the same Wi-Fi or office network, it connects directly for lowest latency, highest throughput, and zero relay traffic.
2. **Tailscale (`100.64.x.x` — second priority)** — If the local address does not answer, it uses your Tailscale private address for direct peer-to-peer traffic without touching a relay.
3. **Direct over the internet** — If your Space uses a relay, both sides meet there and then try to connect to each other directly. That works through most home routers.
4. **Relay (automatic fallback)** — If nothing else works (such as behind strict corporate firewalls), everything goes through the encrypted relay.

Every network path uses the same end-to-end encryption.

While a device is paired, the daemon answers at UDP port 7345: see [`listen`](./cli/commands.md#spaces--pairing). Check every path from a paired device with `sei host ping <name>`.

### Live Upgrades

- **No waiting for timeouts**: All paths are tried at the same time, so none has to fail before the next one starts.
- **Automatic upgrade & fallback**: A connection moves to a better path while it is in use, such as from the relay to your Wi-Fi, and to another one when its path goes silent for 5 seconds. Your session goes on.
- **Visible path**: `sei device list` shows how each device is connected now. A badge for it in the apps is planned.
- **No relay unless you name one**: A device goes only to the relay that its Space names. Without one it looks on the local network and Tailscale, and contacts nobody else. Only `sei space retry <name>`, or the user of an app who asks for that, has it look at the official relay once.
- **Your public address**: The official relay cannot tell a device or a Space the address that it has on the internet, and without that nothing goes directly between different networks. So where that relay is used, Sei also asks a public server of Cloudflare, `stun.cloudflare.com`: when it starts, after a change of the network, and when a direct connection that it opened is lost. That server sees the address, and hears nothing about you, your Space or your devices. With a relay of your own, without a relay, and with `--offline`, nobody is asked.

Your `sei daemon` makes an **outbound** connection to the relay, and your phone or laptop meets it there. No inbound ports ever need to be opened on your computer.

---

## Security & Privacy Guarantees

- **End-to-end encrypted**: Every prompt, diff, terminal stream, and approval card is encrypted between your paired devices before it ever touches the relay.
- **Zero-knowledge relay**: The relay server only forwards encrypted packets. Even if a relay server is compromised, it cannot read your code or modify messages without detection. It does see which devices and Spaces talk to each other, from which network addresses, when, and how much passes.
- **Zero-account public-key pairing**: Pair devices directly via QR code or a one-time pairing link — first-time pairing uses the same end-to-end encrypted connection, on which an unknown device can do nothing but use its one-time invitation, and the relay never sees plaintext data.
- **Instant, authenticated per-device revocation**: If you lose your phone, revoke just that device (`sei device revoke <id>`) — its connection is terminated within a second without affecting your other devices. A device learns that it was revoked only from the Space itself, over the encrypted connection, so a relay cannot make it believe that.
- **Off by default on fresh installs**: A Space uses a relay only once you named one or signed in to the official one. Running `sei daemon start --offline` disables all external relay traffic completely.

---

## Using a Relay

### The Official Relay

It is free, and the owner of a Space signs in there once:

```bash
sei relay login
```

Open the address that it prints in any browser, sign in with Google, GitHub, Apple or a code by mail, and enter the code. Go on only if the page shows the same fingerprint as the terminal. The Space uses the relay from then on. Devices never sign in, and those that are paired need no new pairing. A device that was away meanwhile finds the Space with `sei space retry <name>`.

- **What it sees**: which Spaces and devices of an account talk to each other, from which network addresses, when, and how much. It cannot read what they send. The [privacy policy](https://sei.dev/privacy) says what is kept, and for how long.
- **What it promises**: it is shared, so each account has a limit for speed and for a day, and it can be closed or down. Direct connections and your local network go on without it.
- **Leave it** with `sei relay logout`.

### Enable via the Desktop App (planned)

1. Open **Settings › Network › Relay**.
2. Turn on **Enable Relay**.
3. Click **Pair Device** and scan the QR code from your phone or another computer.

### Use Your Own Relay via the CLI

```bash
sei space set-relay https://relay.example.com
sei device pair
```

On the other machine, run the link it prints:

```bash
sei space add '<link>' --name home
sei --host home agents
```

Pairing works across different networks, for example between your Mac at home and a laptop elsewhere. The Sei apps, which will scan the QR code instead, are planned.

---

## Self-Hosting `sei-relay` (100% Open Source)

`sei-relay` is **100% open source** and is the same program that the official relay runs. It has [its own repository](https://github.com/seidotdev/sei-relay). You need a computer that your devices reach from wherever they are, a name for it, and a certificate that browsers and phones trust.

There is no released version yet, so build it there with Docker, as its [README](https://github.com/seidotdev/sei-relay#run-your-own) says. Open TCP 443 and UDP 7842 on that computer, and start it:

```bash
sei-relay --url https://relay.example.com --https '[::]:443' \
  --tls-cert fullchain.pem --tls-key privkey.pem --allow-space <endpoint-id>
```

- **`--allow-space` names who may use it.** `sei relay status` shows the `endpoint ID` of your Space. Without this option, every Space may use your relay. Devices need no entry.
- **UDP 7842 is for direct connections.** It tells devices their public address. Without it, nearly everything between different networks goes through the relay.
- **`--url` is the address as your devices write it.** Give each one if there are several, such as one for your home network.

See if it runs with:

```bash
curl https://relay.example.com/healthz
```

---

## Pointing `sei daemon` to Your Self-Hosted Relay

Name it in `config.toml` in the Space directory, then restart the daemon with `sei daemon stop`. Your daemon and your devices can use different addresses for the same relay, such as when the daemon sits inside a private network:

```toml
[relay]
endpoint = "https://relay.internal.example.com:8443" # where the daemon connects to
public_endpoint = "https://relay.example.com"        # where devices connect to, if different
```

The daemon uses it from then on, while a device is paired or invited.

### Zero Client Setup

`sei device pair` puts the address for devices into the link, so they need no configuration of their own.

### Switching Relays Without Re-Pairing

Your Space's identity is tied to its keys, not to a relay address. To move to a different relay, run:

```bash
sei space set-relay https://relay.example.com
```

Sei first checks that the new relay answers. Devices and [Workers](multi-machine/overview.md) that are connected follow at once, and their turns go on. For one more minute the Space also answers at the earlier relay, and tells whoever comes there where it is now. After that, a device that was away learns it on the same network or Tailscale.

To bring along a device that is elsewhere, run `sei space link` on the Space's machine and `sei space add <link>` on the device. On a Worker, use `sei worker join <link>`. The Space signs the link. It lets nobody else into the Space, but whoever has it can use the relay for 5 minutes.

---

## Previewing a Remote `localhost`

An application on a paired device can open the page of a development server that a workspace runs on the Space's machine, over the same encrypted connection. You need no SSH tunnel. The service must be in the project's approved configuration with a `previewUrl`, and the device needs the right `terminal.write`. [Pages of a service](sdk/quickstart.md#pages-of-a-service) shows how an application does it.

---

## Troubleshooting

- **Run diagnostics first**: Run `sei host ping <name>` on the paired device to test each path to the Space step by step.
- **A relay of Sei 0.1 does not work any more**: Sei ignores addresses that start with `ws://` or `wss://`. [Run a new one](#self-hosting-sei-relay-100-open-source).
- **Corporate firewall**: The connection to the relay is an ordinary outbound one to its address, such as port `443`. It works where UDP is blocked.
- **The relay is in use by another `sei`**: On each device, one `sei` at a time uses the relay for a Space. End the other one, or connect to the same network.
- **Lost or revoked device**: Run `sei device list` and `sei device revoke <id>`. A revoked device receives an explicit revocation notice and stops reconnecting immediately.
- **Key fingerprint warning**: If Sei says that a host's key does not match the paired one, do **not** ignore it — whoever answers there is not the Space you paired with. Check that machine before you pair again.
