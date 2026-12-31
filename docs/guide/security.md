# Security & Approvals



Sei is designed so you can delegate real engineering work to AI agents without handing over unrestricted access to your keys, repositories, or devices.

## Key Protections

### 1. Zero-Account Public-Key Security
Every connection between your devices, remote Workers, and `sei daemon` is authenticated and end-to-end encrypted using **device-local cryptographic public keys**, paired directly via QR code or one-time pairing link (`sei device pair`) with zero cloud account required:

- **Dedicated keys — your `~/.ssh` keys stay untouched**: Sei generates its own purpose-separated encryption and signing keys and never reads or reuses your personal `~/.ssh` private keys. An application can keep its key in the keychain of the system. The `sei` command keeps its own in a file that only you can read. Unattended background `sei daemon` and remote `sei worker` services store dedicated owner-only (`0600`) identity files so headless servers restart cleanly without interactive unlock prompts, while a local Worker on the same machine communicates over an owner-only local socket with no extra keys (co-located same-user interactive processes share the owner's local trust domain; capability isolation and anti-self-approval apply strictly to sandboxed executions and remote Workers).
- **Works offline and across networks**: Once paired, your devices connect directly, over LAN, Tailscale or the internet, or through the open-source `sei-relay`, using their pinned public keys, and you can revoke any individual device immediately:

```bash
sei device list
sei device revoke <device-id>
```

- **Give a device less than everything**: `sei device pair --scope <id>,...` limits it to the projects and Sessions you name. Sei checks that again for every read, every change, and when an input that waited is finally sent. Such a device can read, stop, and refuse what waits for an approval. It can have something run only in Sessions of a [sandbox workspace](../cli/commands.md#sandboxes), because nothing else keeps what a harness does inside of the project: in every other Session it cannot send a prompt or guidance, release the queue or switch the harness. It can watch a terminal in its projects, but not open, close or type in one. An input that already waits is paused when its device loses access to the whole Space. A device with access to the whole Space can prompt any Session and use any terminal, and so do what you could do on that machine, so pair only devices you trust that much. `--allow` names the [rights](../cli/commands.md#rights-of-a-device) one by one, and `sei device access` changes them later. No device can run Pi, which works only for somebody at the machine's own terminal.

- **Headless servers, managed from elsewhere**: A paired device with the right to do so approves new devices and Workers. No desktop session is needed on the server. Sei also runs no hardware-fingerprinting probes at startup, so endpoint security tools do not flag it.

### 2. Centralized Credential Isolation
On this machine, a coding CLI uses its own login unless you [give the key to Sei](../cli/commands.md#credentials-that-sei-keeps) and allow each project what it may be used for.

API keys, OAuth tokens, and authorized provider subscriptions stay on your `sei daemon` host. A remote Worker never gets one, on disk or in a variable: what runs there asks the Space's machine, with a permission that holds only for that Session. Every outbound request made on behalf of an agent is checked against explicit named grants and protected against private-network and cloud metadata SSRF attacks. Sei rejects wildcard grants (such as access to every repository) when you save them.

- **Secrets stripped from agent environments**: Even in interactive local Sessions, Sei removes secret-shaped environment variables (such as `*_TOKEN`, `*_KEY`, `*_SECRET`, `*_PASSWORD`, `AWS_*`, `GH_TOKEN`, and `GITHUB_TOKEN`) from agent processes by default. A prompt-injected `env` command therefore cannot leak your shell secrets. Allow a variable per project when an agent really needs it.
- **Secrets in history & screen-share protection** — Sei scrubs known vault secret values, secret patterns, and embedded credentials from streaming frames, tool output, provider errors, and logged URLs before they are streamed or written to permanent history, and intercepts pasted keys locally before sending so you can store a vault reference instead. Broadcast / screen-share mode defaults to fail-closed masking while settings load, hiding pairing links, QR codes, device and Worker identifiers, sensitive window titles, and live secret values on arrival. Only your user account can read the local database files.
- **Agents cannot impersonate each other**: When one agent steers, stops, or reconfigures another, Sei checks a permission issued by your Space. The name an agent claims for itself is never trusted as proof.
- **Other programs can only suggest**: A program that uses `sei mcp serve` gets three tools: list the projects with their folders, submit a Task, and ask how far a Task is that it submitted. It gets no Session, no terminal, no conversation of a Bot and no decision. What it submits is a **draft Task** that waits for your approval, and the card in `sei feed` shows its whole text and the name that the program gave. That name is not checked, so go by the text. Your approval is for that one Task: the next one waits again. The program gets a stable Task ID at once. The same request with the same key always gets the same Task, however much later, and the same key with other content is refused. At most 50 such drafts wait at once. Only programs on the Space's own machine can do this, not a paired device.

#### Purging

A purge empties text for good. `sei diary erase-event <event-id>` empties one event that is not archived. `sei session purge <session-id>` empties everything a Session wrote itself, archived or not. An archived event can only go with its whole Session. `sei bot files erase <bot>/<file>` empties [a file of a Bot](bots-and-sessions.md#edit-the-files-with-your-own-editor) in all its versions. The time, the order, the kind and a digest of each event stay.

It takes three steps, and Sei never does one for you:

1. **Look.** Without an option, the command shows what would go, who can read it now, and what it does not reach. It changes nothing.
2. **Permit.** `--allow` permits exactly what is shown. The permission works once, within 15 minutes, and only for that content. If anything about it changes, for example because somebody forks the Session, look and permit again.
3. **Confirm.** `--grant <permission-id>` purges it. If the answer gets lost, run the same command again: it tells you how the purge ended and purges nothing more.

Steps 2 and 3 need somebody at a terminal of this machine who types what the command asks for. Scripts, pipes, paired devices and commands run by a coding agent are refused. This protects you from accidents, not from a hostile program: whatever runs under your user account can pretend to be you at a terminal, and could delete the files of the Space as well.

If a Bot repeated the event in a [Task](./feed-and-tasks.md#what-a-task-goes-back-to), word for word, the copies go too: in the text of the Task, in the Bot's own request, and in what the agent of the Task was given, together with the results of that turn. The command counts them, and names the Sessions that they are in. If such a Session is archived, purge that one first.

The same holds for a [result](./feed-and-tasks.md#work-from-exact-versions) that goes with what you purge: where another Task worked from it, what its agent was given goes too, and so on from there.

Forks share history with their source. Without `--shared`, what a fork still reads stays, and the command names those forks. A Session that is working is never purged; stop it first.

The snapshots of the code that the Session made go with it, except those that belong to a part a fork still reads. Your files, commits and branches stay as they are. In a Git repository, Sei removes its own references, and Git removes the content at its next cleanup. A snapshot in a repository that is not at its place then, such as on a disk that is not attached, stays there.

Sei can also delete the harnesses' own records of these conversations, whole, if you add `--vendor-transcripts` when you permit the purge. It then tells you for each file whether that worked. On [another machine](../multi-machine/overview.md) that ran the Session, the whole copy of its files goes, with everything the harness kept beside it; if the machine is away, that happens as soon as it is connected again.

A purge writes the database anew, so for a short time it needs free disk space of twice the database's size. When that is done, it makes a new [automatic backup](#automatic-backups) and deletes every older one. The purge is not finished until then.

#### After a purge

The next turn of every Session that could read the text starts in a new native session, which never knew it. Clients that show the history load it again. Queued inputs, saved run inputs, titles made of the text, search results and the daily Markdown files are cleared too.

**Retry** closes for runs that need purged input. **Run Again** can use a complete, independent current task definition. Supply missing input yourself. Sei will not recover it from an old provider conversation.

Sei withdraws unsent requests and checks uncertain deliveries without resending them. Purging cannot recall messages already delivered. Content previously read with authorization into another independent Session belongs to that Session's own lifecycle: purging the source Session cuts future references without rewriting other Sessions' history or archived objects. The text of a Task stays too when you purge its Session.

After you confirm, Sei saves the scope of the purge outside the database so it can finish after an interruption. You cannot roll back to a point before the purge.

- **Access blocked** means you can no longer open, search or resume the affected content. Local cleanup continues in the background.
- **Action needed** shows what is blocking cleanup. If the disk is full, free space. Sei retries automatically.
- **Purged** means Sei has cleared the affected local copies it manages. That includes its automatic backups, and not the backups that you made. Offline devices still need to reconnect.

When you restore a backup, Sei reapplies purge records before allowing access. If it cannot verify that those records are complete and current, the restored data stays isolated.

The confirmation also names two limits:

- **Independent copies stay.** Results that were shared, provider transcripts, clones of the Space, and backups or exports you made yourself may still hold the text. Review `--vendor-transcripts` before you permit the purge.
- **A whole disk that silently goes back in time.** If a disk or virtual machine is put back to an earlier state, Sei's records of the purge go back with it. Sei may be unable to notice, and the purged text may be readable there again.

#### Automatic backups

While the daemon runs, Sei copies the database to `backups/auto` in the Space's directory: at most once an hour, only after something changed, and it keeps the latest five. Each one is checked before it counts. They need up to five times the disk space of `sei.db`.

They help when the database is damaged. They do not replace a backup elsewhere: they are on the same disk, and they do not hold attachments and archived history, which stay in the Space's `blobs` directory.

For a copy elsewhere, use [`sei space export`](../cli/commands.md#moving-copying-and-recovering-a-space), or `sei daemon db backup <path>` together with a copy of `blobs`. Agents go on working meanwhile. A backup made with `sei daemon db backup` is not encrypted, so keep it as safe as the Space itself. A later purge does not reach it.

`sei daemon db verify` checks the database, a part of the stored files and the newest automatic backup.

To read one, stop the daemon, make an empty directory that only you can open (`chmod 700`), and copy the backup there under the name `sei.db`. Copy `blobs`, `purge` and `revoked` from the Space next to it, as far as they exist. Then use `sei --home <that directory> logs <session-id>`. If you installed another version of Sei since the backup was made, run `sei --home <that directory> daemon upgrade` first. It can only be read; nothing in it can be continued. Delete the directory when you are done, because a later purge does not reach it.

#### Restoring or copying a Space

A backup can be whole and still be older than a payment, a message or a revoked permission. So Sei treats every copy as read-only, and only lets a Space go on where it can show that nothing is missing. The [commands](../cli/commands.md#moving-copying-and-recovering-a-space) follow three ways:

- **Move** when the original machine is available. It stops the Space there before anything is copied and names the one directory that may go on. If the file or an answer is lost, the Space stays stopped until the other machine has it, or has given it up. Paired devices follow the signed handoff and need no new pairing. Inputs that waited are paused, and vendor conversations are rebuilt from Sei's history.
- **Recover** when you no longer trust the Space's keys, or another machine may have had them. It needs the recovery code you made earlier, your confirmation that no other machine still runs the Space, and the Space's own directory in its last state. Sei makes new keys and ends every pairing. Everything stays stopped until you release it with `sei estop --release`, and standing permissions hold again only if you name them there. A copy is refused, because it cannot show which requests, spending or deliveries came after it.
- **Clone** to read a Space's history in a new Space. It cannot be merged into an existing one. Credentials, approvals, scheduled work and queued messages stay behind. A message that waited when the copy was made may have been sent since, so check there first. Sei will not send it again.

A backup is opened as a clone. Sei first adds what was purged and revoked since, from the directory it was made from. If that directory is gone, or older than the backup, nothing in the backup is shown. You can still start an empty Space.

You can purge content and revoke access on the host while offline. Neither action needs a second device. Sei keeps records of both outside the database, so an older database that is put back is noticed: the records are applied again, and the Space can only be read. If some of those records are missing or damaged, the Space does not open at all, and it cannot be cloned.

**What a backup cannot protect you from.** If the entire disk silently rolls back, including those records, Sei may be unable to detect it. Text purged after that point can then be readable again, and access revoked after it can work again. After you restore a disk or virtual machine yourself, purge and revoke again what you had since. Every backup, clone and export is also a copy of its own: a later purge in Sei does not reach it, so delete the ones you no longer need.

Nothing in a clone can be continued or retried. Purging either Space does not erase the other copy.

### 3. Progressive Sandbox Isolation
Sei matches execution isolation to the trust level of each workload:

- **Interactive Local Sessions**: Sessions you run directly on your own machine run natively with process-group cleanup, memory headroom guardrails, and runaway disk-write protection. On Linux, each Session gets its own memory slice, so if memory runs out the system stops only the runaway Session, never `sei daemon` or other Sessions.
- **Sandbox Workspaces**: `sei workspace new <project-id> --checkout sandbox` gives a Session a copy of the repository that nothing gets out of. It has no logins, no view of your other files, and no network except what you allowed for the project. If this machine cannot isolate it, nothing runs. See [Sandboxes](../cli/commands.md#sandboxes).
- **Background Bots & Triggers**: Run inside default-deny OS sandboxes with isolated Git directories (preventing cross-task tampering with shared Git hooks or refs), strict environment allowlists, and no direct internet access — all allowed outbound calls pass through Sei's credential-free local proxy.
- **Untrusted External Senders & Fork PRs (Zero Local Execution)**: Messages from untrusted external senders and external fork pull requests never execute code on your machines. They are persisted strictly as intake summaries or pending review cards while fork PR code verification is delegated to your Git forge's CI, and external channels never send automatic replies. When a scheduled Goal check reads third-party content from an external channel, the host filters pure metadata first and summarizes third-party message bodies through an ephemeral write-free read-only Session (no shell, no file or memory writes, no outbound tools) inside randomized untrusted-data fences — raw third-party text never enters your Bot's private primary dialogue, and a separate read-only Session drafts proposals. They wait for your approval unless a [standing approval for that check](./triggers.md#what-a-suggestion-becomes) covers the new work. Previously rejected work always requires your explicit approval.
- **Scope-Bound Capability Tokens**: Layered onto sandboxed and remote executions — short-lived, scope-bound tokens are issued separately per proxy route class (LLM, Git, and individual connectors) so child processes cannot cross-call unrelated endpoints, and cannot be replayed from another host or task.

### 4. Safe Repository, MCP & Skill Defaults
Cloning or opening a third-party repository never auto-executes hidden code:

- **Disabled by Default**: Repository-provided hooks, `.mcp.json` files, skills, and triggers stay disabled until you explicitly review and approve them — even when running native coding CLIs inside that repository.
- **MCP Tool Pinning & Scanning**: Approved MCP tools are pinned by cryptographic hash of their names, descriptions, parameter schemas, and annotations. If an MCP server changes a tool definition mid-session, Sei holds that tool back until you approve it again ([how](../cli/commands.md#tools-that-your-agents-share)). `sei mcp pins` points out text that is written to mislead a model, such as hidden characters or an order to keep something from you; that nothing is found does not make a tool harmless. Known secrets are taken out of what tools answer.
- **Verified Skills**: Third-party skills are verified by deterministic content hashes (rejecting symlinks and path traversal). Your personal skills in `~/.agents/skills` load by default; skills from a repository still need your approval.
- **Your Worktree Stays Clean**: Sei keeps its injected prompts and helper files outside your Git worktree, so an automated commit can never include Sei's own files.

### 5. Explicit Approval Gates
Explicit grants are always the sole source of execution authority — standing approvals bind to a specific Bot, scope, and model, and automatic quota failover only rotates between authorized sibling accounts of the same model and data destination. Routine in-turn tool permissions inside a pre-authorized capability and budget envelope are checked deterministically by the host with zero model calls. Sensitive actions — such as destructive shell commands, external network sends (distinct from opening a PR to an already-authorized repository under explicit outbound grants), or merging to protected branches — pause automatically and send an **Approval Card** to your **Feed**. Nothing proceeds until you approve it on desktop or mobile (or explicitly sign a bounded standing policy scoped to named paths, passing checks, budget caps, and instant revocation). Lock-screen and watch approvals are limited to low-risk cards; merges always require an in-app biometric unlock.

### 6. Offline, Privacy-First & User-Owned Observability
Sei ships with **zero default telemetry** and never shows startup ads or promotional prompts. Should a later version share how its features are used, it [tells you first, and any one ban stops it](../cli/commands.md#product-telemetry). Vendor CLIs have their own telemetry settings. Sei preserves [explicit opt-outs](../cli/commands.md#where-time-and-tokens-went) from the environment that started the daemon or Worker. These settings do not block requests to your model provider. Each of these is separate, and turning off one says nothing about the others:

| What goes out by itself | To whom | When |
|---|---|---|
| Product telemetry | The makers of Sei | Never in this version. [What a later one would share](../cli/commands.md#product-telemetry) |
| Connections of your devices | The [relay](../relay.md) that you chose, and with it a server that tells your address | Only while a relay is set. What goes through it is encrypted |
| Looking for newer versions of Sei | Whoever serves the public files with the versions. They see your address, the time and which files | Never in this version. [What a later one does](../cli/commands.md#newer-versions) |
| What agents ask, and what their CLIs report | The providers of your coding CLIs | While they run. Their own settings and policies apply |
| Your own monitoring | The collector that you name | Only if you turn it on, see below |

You can run completely air-gapped or offline with local models:

```bash
sei daemon start --offline
```

When operating larger fleets, you can optionally enable **user-owned observability** pointing to your own local or private OpenTelemetry (`OTLP`) collector and low-cardinality Prometheus `/metrics` endpoint (including in `--offline` mode for loopback or declared private collectors). Exported traces and counters hide custom model names. After you change the collector address or restart with export off, Sei does not forward the previous backlog. Use `sei trace` locally for the full model names and tool timings. See [where time and tokens went](../cli/commands.md#where-time-and-tokens-went). You can also check a stored history offline with `sei debug replay`, and write finished work to local files with `sei corpus export`: known secrets are replaced, and everything else is as it was said.
