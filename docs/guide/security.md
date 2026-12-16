# Security & Approvals

Sei is designed so you can delegate real engineering work to AI agents without handing over unrestricted access to your keys, repositories, or devices.

## Key Protections

### 1. Free Sei Account UX, Public-Key Security Underneath
Sei offers a **free-forever Sei Account** by default so your Spaces sync automatically across desktop, mobile, and Web, and you can invite teammates by email. Under the hood, every connection is still authenticated and end-to-end encrypted using **device-local cryptographic public keys**:

- **Dedicated keys — your `~/.ssh` keys stay untouched**: Sei generates its own purpose-separated encryption and signing keys and never reads or reuses your personal `~/.ssh` private keys. On desktop, mobile, and Web apps, keys are generated as non-exportable hardware-backed keys in your OS Keychain / Secure Enclave / Android Keystore / WebCrypto. Unattended background `sei daemon` and remote `sei worker` services store dedicated owner-only (`0600`) identity files so headless servers restart cleanly without interactive unlock prompts, while a local Worker on the same machine communicates over an owner-only local socket with no extra keys (co-located same-user interactive processes share the owner's local trust domain; capability isolation and anti-self-approval apply strictly to sandboxed executions and remote Workers). New devices paired via Sei Account confirm a 6-digit commit-reveal verification code bound to both public keys, the Space, role, and permission scopes; the Sei Account service acts only as a public-key directory and Space roster — it never sees your code, prompts, diffs, or terminal output.
- **Trusted-device confirmation**: Whenever a new phone or laptop signs into your account, an existing trusted device must confirm a 6-digit verification code before the new device gains access.
- **Works even if the cloud is unreachable**: Once paired, your devices connect directly over LAN, Tailscale, or Relay using their pinned public keys.
- **No-account mode always available**: Click **Continue without an account** anytime to pair exclusively via QR codes / pairing links, or revoke any individual device immediately:

```bash
sei devices list
sei devices revoke <device-id>
```

- **Headless servers, managed from your app**: From a paired app, you can unlock a headless server's secrets vault and approve new devices and Workers remotely. No desktop session is needed on the server. Sei also runs no hardware-fingerprinting probes at startup, so endpoint security tools do not flag it.

### 2. Centralized Credential Isolation
API keys, OAuth tokens, and authorized provider subscriptions stay on your `sei daemon` host. Remote Workers and collaborators' sessions never receive plaintext keys on disk or in environment variables (if the Owner explicitly enables the per-provider *"each Worker signs in by itself"* fallback on Owner-trusted Workers, the zero-plaintext guarantee applies strictly to proxied providers while that provider's credentials live in an isolated Sei-managed directory mounted solely for that provider and never shared with non-Owner roles). Every outbound request made on behalf of an agent is checked against explicit named grants and protected against private-network and cloud metadata SSRF attacks. Sei rejects wildcard grants (such as access to every repository) when you save them.

- **Secrets stripped from agent environments**: Even in interactive local Sessions, Sei removes secret-shaped environment variables (such as `*_TOKEN`, `*_KEY`, `*_SECRET`, `*_PASSWORD`, `AWS_*`, `GH_TOKEN`, and `GITHUB_TOKEN`) from agent processes by default. A prompt-injected `env` command therefore cannot leak your shell secrets. Allow a variable per project when an agent really needs it.
- **Secrets kept out of history & complete purges**: Tool output, provider error messages, and logged URLs are scrubbed of known secrets and embedded credentials before they are written to permanent history. Sei's local database files are readable only by your user account. Purging a Session records the purge in the database first and then idempotently deletes sealed object files via a durable outbox, clearing sealed titles/reports, linked result reports, queued message text, and pending outbound payloads so purged text cannot resurface when rebuilding the search index. Once a sealed delegated Session's cold object is purged, its permanent audit record rests on the seal summary row and Run history rather than per-event envelopes.
- **Agents cannot impersonate each other**: When one agent steers, stops, or reconfigures another, Sei checks a permission issued by your Space. The name an agent claims for itself is never trusted as proof.
- **Allowlisted Bot capabilities & draft task proposals**: When external editors or tools call a Bot (for example over local `sei mcp`, planned team APIs, or cross-organization federation), they can only invoke explicitly exported capabilities or submit a bounded task proposal that lands as a **draft task** awaiting your approval gate and immediately returns a stable task ID. Callers never get raw access to internal Sessions, terminals, or the Owner's implicit privileges. Every call checks the intersection of caller grant, exported capability, Bot policy, and Space policy, enforces caller budgets and data-destination rules, deduplicates permanently by idempotency key, and rejects retries that reuse a key with different parameters. Approving the gate promotes the same draft task to ready without issuing a second ID.

### 3. Progressive Sandbox Isolation
Sei matches execution isolation to the trust level of each workload:

- **Interactive Local Sessions**: Sessions you run directly on your own machine run natively with process-group cleanup, memory headroom guardrails, and runaway disk-write protection. On Linux, each Session gets its own memory slice, so if memory runs out the system stops only the runaway Session, never `sei daemon` or other Sessions.
- **Background Bots, Triggers & External PRs**: Run inside default-deny OS sandboxes with isolated Git directories (preventing cross-task tampering with shared Git hooks or refs), strict environment allowlists, and no direct internet access — all allowed outbound calls pass through Sei's credential-free local proxy.
- **Cloud & Untrusted Workloads**: Run inside hardware-isolated microVMs with no direct network interface and default-deny outbound policies. Before microVM isolation is enabled, messages from untrusted external senders are persisted as intake summaries or pending review cards with zero agent process execution, and external channels never send automatic replies.
- **Orthogonal Scope-Bound Capability Tokens**: Layered independently onto sandboxed and remote executions (alongside OS or microVM containment, never replacing it) — short-lived, scope-bound tokens are issued separately per proxy route class (LLM, Git, and individual connectors) so child processes cannot cross-call unrelated endpoints, and cannot be replayed from another host or task.

### 4. Safe Repository, MCP & Skill Defaults
Cloning or opening a third-party repository never auto-executes hidden code:

- **Disabled by Default**: Repository-provided hooks, `.mcp.json` files, skills, plugins, and triggers stay disabled until you explicitly review and approve them — even when running native coding CLIs inside that repository.
- **MCP Tool Pinning & Scanning**: Approved MCP tools are pinned by cryptographic hash of their names, descriptions, parameter schemas, and annotations. If an MCP server silently changes a tool definition mid-session, Sei quarantines it immediately until you re-approve it (`sei mcp trust <server>`). Tool descriptions are scanned for hidden prompt-injection patterns, and tool outputs are scrubbed of known secrets.
- **Verified Skills**: Third-party skills are verified by deterministic content hashes (rejecting symlinks and path traversal). Your personal skills in `~/.agents/skills` load by default; skills from a repository still need your approval.
- **Your Worktree Stays Clean**: Sei keeps its injected prompts and helper files outside your Git worktree, so an automated commit can never include Sei's own files.
- **Anti-Poisoning Shared Caches**: Trusted branch builds populate shared dependency and compilation caches; untrusted runs read from shared caches for fast builds while writing only to disposable per-task scratch layers.

### 5. Explicit Approval Gates
Explicit grants are always the sole source of execution authority — standing approvals bind to a specific Bot, scope, and model, and automatic quota failover only rotates between authorized sibling accounts of the same model and data destination. Routine in-turn tool permissions inside a pre-authorized capability and budget envelope are checked deterministically by the host with zero model calls. Sensitive actions — such as destructive shell commands, external network sends (distinct from opening a PR to an already-authorized repository under explicit outbound grants), or merging to protected branches — pause automatically and send an **Approval Card** to your **Feed**. Nothing proceeds until you approve it on desktop or mobile (or explicitly sign a bounded standing policy scoped to named paths, passing checks, budget caps, and instant revocation). Lock-screen and watch approvals are limited to low-risk cards; merges always require an in-app biometric unlock.

### 6. Offline, Privacy-First & User-Owned Observability
Sei ships with **zero default telemetry** — nothing is ever sent to vendor servers — and never shows startup ads or promotional prompts. You can run completely air-gapped or offline with local models:

```bash
sei daemon --offline
```

When operating larger fleets, you can optionally enable **user-owned observability** pointing to your own local or private OpenTelemetry (`OTLP`) collector and low-cardinality Prometheus `/metrics` endpoint (including in `--offline` mode for loopback or declared private collectors). Traces follow every hop from app to Worker to model call, attributing exact cost, token, cache-hit, and latency metrics per task and Goal, and you can inspect or replay captured sessions offline with `sei debug replay`.
