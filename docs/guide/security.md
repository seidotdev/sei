# Security & Approvals

> Purge and recovery controls are planned features.

Sei is designed so you can delegate real engineering work to AI agents without handing over unrestricted access to your keys, repositories, or devices.

## Key Protections

### 1. Zero-Account Public-Key Security
Every connection between your devices, remote Workers, and `sei daemon` is authenticated and end-to-end encrypted using **device-local cryptographic public keys**, paired directly via QR code or one-time pairing link (`sei device pair`) with zero cloud account required:

- **Dedicated keys — your `~/.ssh` keys stay untouched**: Sei generates its own purpose-separated encryption and signing keys and never reads or reuses your personal `~/.ssh` private keys. On desktop, mobile, and Web apps, keys are generated as non-exportable hardware-backed keys in your OS Keychain / Secure Enclave / Android Keystore / WebCrypto. Unattended background `sei daemon` and remote `sei worker` services store dedicated owner-only (`0600`) identity files so headless servers restart cleanly without interactive unlock prompts, while a local Worker on the same machine communicates over an owner-only local socket with no extra keys (co-located same-user interactive processes share the owner's local trust domain; capability isolation and anti-self-approval apply strictly to sandboxed executions and remote Workers).
- **Works offline and across networks**: Once paired, your devices connect directly over LAN, Tailscale, or the open-source `sei-relay` using their pinned public keys, and you can revoke any individual device immediately:

```bash
sei device list
sei device revoke <device-id>
```

- **Give a device less than everything**: `sei device pair --scope <id>,...` limits it to the projects and Sessions you name. Sei checks that again for every read, every change, and when an input that waited is finally sent. Such a device can read and stop, but it cannot have anything run: not by a prompt, guidance, the queue or another harness. Sessions on your own machine are not sandboxed yet, so a prompt could reach far outside of the project. An input that already waits is paused when its device loses access to the whole Space. A device with access to the whole Space can prompt any Session, and through it do what you could do on that machine, so pair only devices you trust that much. No device can run Pi, which works only for somebody at the machine's own terminal.

- **Headless servers, managed from your app**: From a paired app, you can unlock a headless server's secrets vault and approve new devices and Workers remotely. No desktop session is needed on the server. Sei also runs no hardware-fingerprinting probes at startup, so endpoint security tools do not flag it.

### 2. Centralized Credential Isolation
API keys, OAuth tokens, and authorized provider subscriptions stay on your `sei daemon` host. Remote Workers and collaborators' sessions never receive plaintext keys on disk or in environment variables (if the Owner explicitly enables the per-provider *"each Worker signs in by itself"* fallback on Owner-trusted Workers, the zero-plaintext guarantee applies strictly to proxied providers while that provider's credentials live in an isolated Sei-managed directory mounted solely for that provider and never shared with non-Owner roles). Every outbound request made on behalf of an agent is checked against explicit named grants and protected against private-network and cloud metadata SSRF attacks. Sei rejects wildcard grants (such as access to every repository) when you save them.

- **Secrets stripped from agent environments**: Even in interactive local Sessions, Sei removes secret-shaped environment variables (such as `*_TOKEN`, `*_KEY`, `*_SECRET`, `*_PASSWORD`, `AWS_*`, `GH_TOKEN`, and `GITHUB_TOKEN`) from agent processes by default. A prompt-injected `env` command therefore cannot leak your shell secrets. Allow a variable per project when an agent really needs it.
- **Secrets in history & screen-share protection** — Sei scrubs known vault secret values, secret patterns, and embedded credentials from streaming frames, tool output, provider errors, and logged URLs before they are streamed or written to permanent history, and intercepts pasted keys locally before sending so you can store a vault reference instead. Broadcast / screen-share mode defaults to fail-closed masking while settings load, hiding pairing links, QR codes, device and Worker identifiers, sensitive window titles, and live secret values on arrival. Only your user account can read the local database files.
- **Agents cannot impersonate each other**: When one agent steers, stops, or reconfigures another, Sei checks a permission issued by your Space. The name an agent claims for itself is never trusted as proof.
- **Allowlisted Bot capabilities & draft task proposals**: When external editors or tools call a Bot over local `sei mcp`, they can only invoke explicitly exported capabilities or submit a bounded task proposal that lands as a **draft task** awaiting your approval gate and immediately returns a stable task ID. Callers never get raw access to internal Sessions, terminals, or the Owner's implicit privileges. Every call checks the intersection of caller grant, exported capability, Bot policy, and Space policy, enforces caller budgets and data-destination rules, deduplicates permanently by idempotency key, and rejects retries that reuse a key with different parameters. Approving the gate promotes the same draft task to ready without issuing a second ID.

#### After a purge

Before confirming, check which forks share the history. The Owner can erase one event while it remains in active storage with `sei diary erase-event <event-id>`. If the event has been sealed, Sei rejects the request and shows which archive contains it. Removing that archive requires separate confirmation and erases all its contents. After an event is erased, the next turn starts a fresh provider session so the provider cannot reintroduce the text from its local transcript. Sei blocks access first, then clears derived copies including saved run inputs, queued text and search results. A minimal audit record remains. A fork needs its complete, authorized history. If a required segment is missing, the fork stops.

**Retry** closes for runs that need purged input. **Run Again** can use a complete, independent current task definition. Supply missing input yourself. Sei will not recover it from an old provider conversation.

Sei withdraws unsent requests and checks uncertain deliveries without resending them. Purging cannot recall messages already delivered. Content previously read with authorization into another independent Session belongs to that Session's own lifecycle: purging the source Session cuts future references without rewriting other Sessions' history or archived objects, and the confirmation dialog lists any linked Sessions so you can purge them too.

After you confirm, Sei saves the scope of the purge outside the database so it can finish after an interruption. You cannot roll back to a point before the purge.

- **Access blocked** means you can no longer open, search or resume the affected content. Local cleanup continues in the background.
- **Action needed** shows what is blocking cleanup. If the disk is full, free space. Sei retries automatically and keeps older automatic backups until it verifies a new one.
- **Local purge complete** means Sei has cleared the affected local copies it manages, verified a fresh backup and removed the older automatic backups. Offline devices still need to reconnect.

When you restore a backup, Sei reapplies purge records before allowing access. If it cannot verify that those records are complete and current, the restored data stays isolated.

Independently shared results, provider transcripts, and backups or exports you made yourself may remain. Review the separate transcript deletion option before confirming.

#### Restoring or copying a Space

These recovery options are planned. A backup can pass verification and still predate a payment, a message or a revoked permission. Keep the original files until you know which recovery path is available.

You can purge content and revoke access on the host while offline. Neither action needs a second device. If the entire disk silently rolls back, including the records of those actions, Sei may be unable to detect it. A phone that saw a later change can reveal a stale copy. Matching records alone cannot prove that nothing changed afterward.

When you import a backup, Sei checks it in isolation. It must verify that the purge and revocation records are complete and current, then apply them before opening the history. If that check fails, the copy stays isolated. You can still start an empty Space.

- **Move** when the original host is available. It stops accepting changes and authorizes the destination. Devices can stay paired after they verify the handoff.
- **Recover** to keep the original Space only when the previous host can no longer write, you have independent recovery authorization and all records through the last committed change are accounted for. Confirm the takeover to rotate keys. A backup alone cannot establish that no requests, spending or deliveries are missing.
- **Clone** to read verified history in a new Space. You cannot merge it into an existing Space. Old credentials, approvals, scheduled work and queued messages stay inactive. A message shown as pending at backup time might already have reached its destination. Check there before taking any further action. Sei will not resend it.

In a clone, select the material you need to create a new draft task. Old runs cannot be retried or restarted. Review the draft and its permissions separately. You can purge local history even though it is read-only. Once you confirm a copy, purging either Space does not erase the other copy.

### 3. Progressive Sandbox Isolation
Sei matches execution isolation to the trust level of each workload:

- **Interactive Local Sessions**: Sessions you run directly on your own machine run natively with process-group cleanup, memory headroom guardrails, and runaway disk-write protection. On Linux, each Session gets its own memory slice, so if memory runs out the system stops only the runaway Session, never `sei daemon` or other Sessions.
- **Background Bots & Triggers**: Run inside default-deny OS sandboxes with isolated Git directories (preventing cross-task tampering with shared Git hooks or refs), strict environment allowlists, and no direct internet access — all allowed outbound calls pass through Sei's credential-free local proxy.
- **Untrusted External Senders & Fork PRs (Zero Local Execution)**: Messages from untrusted external senders and external fork pull requests never execute code on your machines. They are persisted strictly as intake summaries or pending review cards while fork PR code verification is delegated to your Git forge's CI, and external channels never send automatic replies. When a scheduled Goal check reads third-party content from an external channel, the host filters pure metadata first and summarizes third-party message bodies through an ephemeral write-free read-only Session (no shell, no file or memory writes, no outbound tools) inside randomized untrusted-data fences — raw third-party text never enters your Bot's private primary dialogue, and a separate read-only Session drafts proposals. They wait for your approval unless a [standing approval for that check](./triggers.md#what-happens-when-you-edit-a-check) covers the new work. Previously rejected work always requires your explicit approval.
- **Scope-Bound Capability Tokens**: Layered onto sandboxed and remote executions — short-lived, scope-bound tokens are issued separately per proxy route class (LLM, Git, and individual connectors) so child processes cannot cross-call unrelated endpoints, and cannot be replayed from another host or task.

### 4. Safe Repository, MCP & Skill Defaults
Cloning or opening a third-party repository never auto-executes hidden code:

- **Disabled by Default**: Repository-provided hooks, `.mcp.json` files, skills, and triggers stay disabled until you explicitly review and approve them — even when running native coding CLIs inside that repository.
- **MCP Tool Pinning & Scanning**: Approved MCP tools are pinned by cryptographic hash of their names, descriptions, parameter schemas, and annotations. If an MCP server silently changes a tool definition mid-session, Sei quarantines it immediately until you re-approve it (`sei mcp trust <server>`). Tool descriptions are scanned for hidden prompt-injection patterns, and tool outputs are scrubbed of known secrets.
- **Verified Skills**: Third-party skills are verified by deterministic content hashes (rejecting symlinks and path traversal). Your personal skills in `~/.agents/skills` load by default; skills from a repository still need your approval.
- **Your Worktree Stays Clean**: Sei keeps its injected prompts and helper files outside your Git worktree, so an automated commit can never include Sei's own files.

### 5. Explicit Approval Gates
Explicit grants are always the sole source of execution authority — standing approvals bind to a specific Bot, scope, and model, and automatic quota failover only rotates between authorized sibling accounts of the same model and data destination. Routine in-turn tool permissions inside a pre-authorized capability and budget envelope are checked deterministically by the host with zero model calls. Sensitive actions — such as destructive shell commands, external network sends (distinct from opening a PR to an already-authorized repository under explicit outbound grants), or merging to protected branches — pause automatically and send an **Approval Card** to your **Feed**. Nothing proceeds until you approve it on desktop or mobile (or explicitly sign a bounded standing policy scoped to named paths, passing checks, budget caps, and instant revocation). Lock-screen and watch approvals are limited to low-risk cards; merges always require an in-app biometric unlock.

### 6. Offline, Privacy-First & User-Owned Observability
Sei ships with **zero default telemetry** — nothing is ever sent to vendor servers — and never shows startup ads or promotional prompts. You can run completely air-gapped or offline with local models:

```bash
sei daemon start --offline
```

When operating larger fleets, you can optionally enable **user-owned observability** pointing to your own local or private OpenTelemetry (`OTLP`) collector and low-cardinality Prometheus `/metrics` endpoint (including in `--offline` mode for loopback or declared private collectors). Traces follow every hop from app to Worker to model call, attributing exact cost, token, cache-hit, and latency metrics per task and Goal; you can replay active or sealed sessions deterministically offline with `sei debug replay`, and export anonymized, redacted evaluation or fine-tuning datasets locally with `sei corpus export`.
