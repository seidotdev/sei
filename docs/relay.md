# Relay

**Sei Relay** lets your phone, laptop, and remote Workers reach your `sei daemon` from any network — without opening firewall ports, setting up a VPN, or signing into a cloud account.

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
- **No relay unless you name one**: A device goes only to the relay that its Space names. Without one it looks on the local network and Tailscale, and contacts nobody else.

Your `sei daemon` makes an **outbound** connection to the relay, and your phone or laptop meets it there. No inbound ports ever need to be opened on your computer.

---

## Security & Privacy Guarantees

- **End-to-end encrypted**: Every prompt, diff, terminal stream, and approval card is encrypted between your paired devices before it ever touches the relay.
- **Zero-knowledge relay**: The relay server only forwards encrypted packets. Even if a relay server is compromised, it cannot read your code or modify messages without detection. It does see which network addresses connect to which Space's route, when, and how much passes.
- **Zero-account public-key pairing**: Pair devices directly via QR code or a one-time pairing link — first-time pairing uses the same end-to-end encrypted handshake inside an isolated pairing-only state (consuming the one-time token and registering the device only after encrypted key confirmation), and the relay never sees plaintext data.
- **Instant, authenticated per-device revocation**: If you lose your phone, revoke just that device (`sei device revoke <id>`) — its connection is terminated within a second without affecting your other devices. Permanent revocation is delivered inside an authenticated handshake response so an untrusted relay cannot spoof a disconnect code to wipe your local pairing.
- **Off by default on fresh installs**: A Space uses a relay only once you named one. Running `sei daemon start --offline` disables all external relay traffic completely.

---

## Using a Relay

> A free official relay is planned. The owner of a Space will have to sign in there once, with `sei relay login`, and no device ever has to. It does not run yet, so for now [run your own](#self-hosting-sei-relay-100-open-source) and [name it](#pointing-sei-daemon-to-your-self-hosted-relay).

### Enable via the Desktop App (planned)

1. Open **Settings › Network › Relay**.
2. Turn on **Enable Relay**.
3. Click **Pair Device** and scan the QR code from your phone or another computer.

### Enable via the CLI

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

`sei-relay` is **100% open source** and is the same code that the public relay will run. You can self-host your own private relay for complete network control or corporate compliance.

### Option 1: Standalone Binary (~3 MB)

There is no released version yet, so build it with [Rust](https://rustup.rs). Then start it on any Linux or macOS server:

```bash
cargo install --locked --git https://github.com/seidotdev/sei sei-relay
sei-relay --listen 0.0.0.0:8443
```

`sei-relay` itself speaks plain `ws://`. Put your standard TLS reverse proxy (such as Caddy or Nginx) in front of it for `wss://`, on the same machine and with `--listen 127.0.0.1:8443`. The relay then takes each visitor's address from the proxy's `X-Forwarded-For` header, so that its limits per address work; from anywhere else it ignores that header.

### Option 2: Docker (planned)

```bash
docker run -d --name sei-relay \
  --restart unless-stopped \
  -p 8443:8443 \
  ghcr.io/seidotdev/sei-relay:latest --listen 0.0.0.0:8443
```

There is no image yet. Verify a running relay with:

```bash
curl http://127.0.0.1:8443/healthz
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

Sei first checks that the new relay answers, and then leaves the earlier one. Devices learn the new relay when they are on the same network or Tailscale.

To bring along a device that is elsewhere, run `sei space link` on the Space's machine and `sei space add <link>` on the device. The Space signs the link. It lets nobody else into the Space, but whoever has it can use the relay for 5 minutes.

---

## Previewing a Remote `localhost`

An application on a paired device can open the page of a development server that a workspace runs on the Space's machine, over the same encrypted connection. You need no SSH tunnel. The service must be in the project's approved configuration with a `previewUrl`, and the device needs the right `terminal.write`. [Pages of a service](sdk/quickstart.md#pages-of-a-service) shows how an application does it.

---

## Receiving Webhooks Behind NAT

> This is a planned feature.

A self-hosted `sei-relay` can optionally forward incoming webhooks (`POST /hook/<space-id>`) to your online `sei daemon`, which verifies each signature before it accepts the event. This lets a home machine without a public IP receive GitHub, Linear, or Slack webhooks. Because third-party webhook providers terminate HTTPS at your self-hosted relay before entering the encrypted tunnel, this optional forwarder sees webhook payloads in transit (an explicit exception to the zero-knowledge relay boundary, intended for self-hosted deployments only) and is off by default.

---

## Troubleshooting

- **Run diagnostics first**: Run `sei host ping <name>` on the paired device to test each path to the Space step by step.
- **Corporate firewall**: The connection to the relay is an ordinary outbound one to its address, such as port `443`. It works where UDP is blocked.
- **The relay is in use by another `sei`**: On each device, one `sei` at a time uses the relay for a Space. End the other one, or connect to the same network.
- **Lost or revoked device**: Run `sei device list` and `sei device revoke <id>`. A revoked device receives an explicit revocation notice and stops reconnecting immediately.
- **Key fingerprint warning**: If Sei says that a host's key does not match the paired one, do **not** ignore it — whoever answers there is not the Space you paired with. Check that machine before you pair again.
