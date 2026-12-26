# Relay

**Sei Relay** lets your phone, laptop, and remote Workers reach your `sei daemon` from any network — without opening firewall ports, setting up a VPN, or signing into a cloud account.

---

## How Relay Works (Automatic `LAN → Tailscale → Relay` Selection)

You never have to manually switch network modes or type IP addresses. Whenever a paired device connects to a `sei daemon`, Sei tries the addresses that the daemon gave it and uses the best path that works, in this order:

1. **Local network (`LAN` — highest priority)** — When your device and `sei daemon` are on the same Wi-Fi or office network, it connects directly for lowest latency, highest throughput, and zero relay traffic.
2. **Tailscale (`100.64.x.x` — second priority)** — If the local address does not answer, it uses your Tailscale private address for direct peer-to-peer traffic without touching a relay.
3. **Relay (`sei-relay` — automatic fallback)** — If neither LAN nor Tailscale is reachable (such as cellular 5G without VPN or behind strict corporate firewalls), connects seamlessly through the encrypted relay.

Every network path — LAN, Tailscale, and Relay — uses the same end-to-end encryption.

The first two need the daemon to listen on a private address of its machine. It does not by default: see [`listen`](./cli/commands.md#spaces--pairing). Check every path from a paired device with `sei host ping <name>`.

### Fast Staggered Probing & Live Upgrades

- **No waiting for timeouts**: Sei probes paths with staggered timing so switching to cellular data connects immediately instead of stalling while LAN times out.
- **Slow networks**: If no path answers quickly, Sei tries them all again and gives each one five seconds.
- **Automatic upgrade & fallback (planned)**: When you walk back onto home or office Wi-Fi, Sei automatically detects the network change and upgrades your active connection from Relay back to **LAN** without dropping your session. When you leave Wi-Fi, it falls back seamlessly to **Tailscale** or **Relay**.
- **Visible path badge (planned)**: Your app's status pill always shows the live active path (`LAN`, `Tailscale`, or `Relay`).

Your `sei daemon` makes an **outbound** connection to the relay, and your phone or laptop meets it there. No inbound ports ever need to be opened on your computer.

---

## Security & Privacy Guarantees

- **End-to-end encrypted**: Every prompt, diff, terminal stream, and approval card is encrypted between your paired devices before it ever touches the relay.
- **Zero-knowledge relay**: The relay server only forwards encrypted packets. Even if a relay server is compromised, it cannot read your code or modify messages without detection. It does see which network addresses connect to which Space's route, when, and how much passes.
- **Zero-account public-key pairing**: Pair devices directly via QR code or a one-time pairing link — first-time pairing uses the same end-to-end encrypted handshake inside an isolated pairing-only state (consuming the one-time token and registering the device only after encrypted key confirmation), and the relay never sees plaintext data.
- **Instant, authenticated per-device revocation**: If you lose your phone, revoke just that device (`sei device revoke <id>`) — its connection is terminated within a second without affecting your other devices. Permanent revocation is delivered inside an authenticated handshake response so an untrusted relay cannot spoof a disconnect code to wipe your local pairing.
- **Off by default on fresh installs**: Relay is only enabled when you explicitly opt in during pairing with `--relay`. Running `sei daemon start --offline` disables all external relay traffic completely.

---

## Using a Relay

> A free official relay is planned. The owner of a Space will have to sign in there once, with `sei relay login`, and no device ever has to. It does not run yet, so for now [run your own](#self-hosting-sei-relay-100-open-source) and [name it](#pointing-sei-daemon-to-your-self-hosted-relay) before you use `--relay`.

### Enable via the Desktop App (planned)

1. Open **Settings › Network › Relay**.
2. Turn on **Enable Relay**.
3. Click **Pair Device** and scan the QR code from your phone or another computer.

### Enable via the CLI

```bash
sei device pair --relay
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
endpoint = "wss://relay.internal.example.com:8443" # where the daemon connects to
public_endpoint = "wss://relay.example.com"        # where devices connect to, if different
```

This only says which relay to use. `sei device pair --relay` is what switches it on.

### Zero Client Setup

`sei device pair --relay` puts the address for devices into the link, so they need no configuration of their own.

### Switching Relays Without Re-Pairing

Your Space's identity is tied to its keys, not to a relay address. To move to a different relay, run:

```bash
sei space set-relay wss://relay.example.com
```

Sei first checks that the new relay answers. It then waits at both relays, and each paired device learns the new one the next time it connects. The earlier relay is left once every device has been there.

If the earlier relay is gone already, run `sei space link` on the Space's machine and `sei space add <link>` on the device. The link is signed by the Space and gives no access by itself.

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
- **Corporate firewall or proxy**: `sei-relay` uses standard outbound HTTPS/WebSocket (`443`) and respects standard `HTTPS_PROXY` / `SOCKS5` proxy settings.
- **Lost or revoked device**: Run `sei device list` and `sei device revoke <id>`. A revoked device receives an explicit revocation notice and stops reconnecting immediately.
- **Key fingerprint warning**: If Sei says that a host's key does not match the paired one, do **not** ignore it — whoever answers there is not the Space you paired with. Check that machine before you pair again.
