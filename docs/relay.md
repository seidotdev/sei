# Relay

**Sei Relay** lets your phone, laptop, and remote Workers reach your `sei daemon` from any network — without opening firewall ports, setting up a VPN, or signing into a cloud account.

---

## How Relay Works (Automatic `LAN → Tailscale → Relay` Selection)

You never have to manually switch network modes or type IP addresses. Whenever your app or a remote Worker connects to a `sei daemon`, Sei automatically probes and chooses the best path in strict priority order:

1. **Local network (`LAN` — highest priority)** — Automatically detects when your device and `sei daemon` are on the same Wi-Fi or office network and connects directly for lowest latency, highest throughput, and zero relay traffic.
2. **Tailscale (`100.64.x.x` — second priority)** — If not on the same LAN, automatically probes your Tailscale private address for direct peer-to-peer traffic without touching a relay.
3. **Relay (`sei-relay` — automatic fallback)** — If neither LAN nor Tailscale is reachable (such as cellular 5G without VPN or behind strict corporate firewalls), connects seamlessly through the encrypted relay.

Every network path — LAN, Tailscale, and Relay — uses the same end-to-end encryption.

### Fast Staggered Probing & Live Upgrades

- **No waiting for timeouts**: Sei probes paths with staggered timing so switching to cellular data connects immediately instead of stalling while LAN times out.
- **Automatic upgrade & fallback**: When you walk back onto home or office Wi-Fi, Sei automatically detects the network change and upgrades your active connection from Relay back to **LAN** without dropping your session. When you leave Wi-Fi, it falls back seamlessly to **Tailscale** or **Relay**.
- **Visible path badge**: Your app's status pill always shows the live active path (`LAN`, `Tailscale`, or `Relay`).

Your `sei daemon` makes an **outbound** connection to the relay, and your phone or laptop meets it there. No inbound ports ever need to be opened on your computer.

---

## Security & Privacy Guarantees

- **End-to-end encrypted**: Every prompt, diff, terminal stream, and approval card is encrypted between your paired devices before it ever touches the relay.
- **Zero-knowledge relay**: The relay server only forwards encrypted packets. Even if a relay server is compromised, it cannot read your code, modify messages without detection, or see who is talking to whom.
- **Works with or without a Sei Account**: Sign in with a free Sei Account for automatic Space discovery across devices, or skip sign-in and pair purely via QR code / one-time pairing link — in both modes, first-time pairing uses the same end-to-end encrypted handshake inside an isolated pairing-only state (consuming the one-time token and registering the device only after encrypted key confirmation), and the relay never sees account details or plaintext data.
- **Instant, authenticated per-device revocation**: If you lose your phone, revoke just that device (`sei devices revoke <id>`) — its connection is terminated immediately without affecting your other devices. Permanent revocation is delivered inside an authenticated handshake response so an untrusted relay cannot spoof a disconnect code to wipe your local pairing.
- **Off by default on fresh installs**: Relay is only enabled when you explicitly opt in during pairing (or pass `--relay`). Running `sei daemon --offline` disables all external relay traffic completely.

---

## Using the Free Official Relay

Sei provides a free-forever, zero-account hosted relay at `wss://relay.sei.dev` with published fair-use rate limits.

### Enable via the Desktop App

1. Open **Settings › Network › Relay**.
2. Turn on **Enable Relay**.
3. Click **Pair Device** and scan the QR code from your phone or another computer.

### Enable via the CLI

```bash
sei pair --relay
```

Scan the printed QR code or paste the pairing link into the Sei app on macOS, Windows, Linux, iOS, Android, or Web. Pairing works across different networks (for example, your Mac at home and your phone on 5G).

---

## Self-Hosting `sei-relay` (100% Open Source)

`sei-relay` is **100% open source** and runs the exact same code as the official hosted relay. You can self-host your own private relay for complete network control or corporate compliance.

### Option 1: Standalone Binary (~3 MB)

Download `sei-relay` from the official releases and start it on any Linux/macOS server or edge VM:

```bash
sei-relay --listen 0.0.0.0:8443
```

Put your standard TLS reverse proxy (such as Caddy or Nginx) in front of `:8443` for `wss://` termination, or terminate TLS directly.

### Option 2: Docker

```bash
docker run -d --name sei-relay \
  --restart unless-stopped \
  -p 8443:8443 \
  ghcr.io/seidotdev/sei-relay:latest --listen 0.0.0.0:8443
```

Verify health with:

```bash
curl http://127.0.0.1:8443/healthz
```

### Option 3: Cloudflare Worker

You can also deploy the open-source Cloudflare Worker build of `sei-relay` directly to your own Cloudflare account:

```bash
npx wrangler deploy
```

---

## Pointing `sei daemon` to Your Self-Hosted Relay

Configure your `sei daemon` in `sei.json` (or via environment variables). Sei supports separate internal (`endpoint`) and client-facing (`public_endpoint`) addresses with independent TLS flags — ideal when your daemon sits inside a VPC while your phone connects over the public internet:

```json
{
  "relay": {
    "enabled": true,
    "endpoint": "relay.internal.example.com:8443",
    "public_endpoint": "relay.example.com:443",
    "use_tls": true,
    "public_use_tls": true
  }
}
```

Equivalent environment variables:

| Variable | Description |
|---|---|
| `SEI_RELAY_ENDPOINT` | Address your `sei daemon` connects to |
| `SEI_RELAY_PUBLIC_ENDPOINT` | Public address embedded in pairing QR codes & links |
| `SEI_RELAY_USE_TLS` | Enable TLS between `sei daemon` and the relay (`true` / `false`) |
| `SEI_RELAY_PUBLIC_USE_TLS` | Enable TLS between client apps and the relay (`true` / `false`) |

### Zero Client Setup

Once `public_endpoint` is set on your daemon, running `sei pair` automatically embeds your self-hosted relay URL into the QR code and pairing link. Your desktop and mobile apps connect through your self-hosted relay automatically without manual configuration.

### Switching Relays Without Re-Pairing

Your Space's identity is tied to its keys, not to a relay address. To move to a different relay, run:

```bash
sei space set-relay wss://relay.example.com
```

Sei sends a signed update to every paired device, and they all reconnect through the new relay. You do not need to pair any device again.

---

## Previewing a Remote `localhost`

From a paired app, you can open a dev server that runs on a remote Worker (`localhost:<port>`) over the same encrypted connection. You do not need an extra SSH tunnel. Only Owners and Members of the Space can open previews.

---

## Receiving Webhooks Behind NAT

A self-hosted `sei-relay` can optionally forward incoming webhooks (`POST /hook/<space-id>`) to your online `sei daemon`, which verifies each signature before it accepts the event. This lets a home machine without a public IP receive GitHub, Linear, or Slack webhooks. Because third-party webhook providers terminate HTTPS at your self-hosted relay before entering the encrypted tunnel, this optional forwarder sees webhook payloads in transit (an explicit exception to the zero-knowledge relay boundary, intended for self-hosted deployments only) and is off by default.

---

## Troubleshooting

- **Run diagnostics first**: Execute `sei doctor` on your host to test LAN, Tailscale, proxy, and relay reachability step by step.
- **Corporate firewall or proxy**: `sei-relay` uses standard outbound HTTPS/WebSocket (`443`) and respects standard `HTTPS_PROXY` / `SOCKS5` proxy settings.
- **Lost or revoked device**: Run `sei devices list` and `sei devices revoke <id>`. A revoked device receives an explicit revocation notice and stops reconnecting immediately.
- **Key fingerprint warning**: If your app displays a red fingerprint mismatch alert, do **not** ignore it — verify whether the daemon's key was intentionally rotated before re-pairing.
