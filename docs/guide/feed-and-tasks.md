# Feed & Tasks

Sei's workspace is organized around two primary hubs in the left sidebar: **Feed** (what agents need from you right now) and **Tasks** (everything planned, running, scheduled, or completed).

---

## Feed

**Feed** is your interactive inbox for updates from running agents and Bots. Instead of hunting through ten terminal tabs, every question, approval, summary, and deliverable lands in Feed as a structured card:

- **Read-only updates** — Completed builds, PR summaries, daily digests, and test reports.
- **Single-choice / multi-choice prompts** — Quick decisions an agent needs before moving forward.
- **Approval cards** — Sensitive shell commands, file writes outside a workspace, or external API calls waiting for your go-ahead.
- **Form cards** — Several questions in one card, with a description for each option, single or multiple choice, and an optional free-text answer.
- **Plan cards** — A step-by-step plan you can comment on per step, ask to revise, approve, or reject.
- **Diff cards** — Review uncommitted edits, checkpoint diffs, and local commits before you click **Approve & Merge**.

All interactive cards render natively on desktop and mobile, and fall back to plain text prompts in the CLI.

### Done Means Done

A Session is not marked complete just because the agent stopped talking. If it still has background shells, terminals, sub-agents, or delegated work running — including work started by its children — Sei keeps the task open and holds back the completion card until that work settles. Work that Sei cannot confirm after a restart appears as a Feed card instead of hanging silently.

### Direct Reply Routing

You can comment on or answer any Feed card directly inline. Your reply is routed straight back to the specific Session or Bot that sent the card — no copy-pasting or switching windows required. If the task has moved to another Bot since the card was sent, your answer goes to the Bot that owns the task now. An answer to a card that has already closed changes nothing, and Sei tells you that it was closed.

### Staying Focused at Fleet Scale

When dozens or hundreds of agents run concurrently, Feed compresses activity so only high-leverage decisions reach you:

- **Clustered Batch Cards** — Similar approvals or green reviews across parallel agents automatically group into a single card. You can **Approve All**, inspect outliers, or promote a recurring approval into a scoped standing policy (`Once`, `Shadow Observe 24h`, or `Standing Policy`).
- **Impact-Based Ordering** — Cards in **Needs You** sort by urgency and how many blocked agents they unblock, not raw arrival time. Opening a card to read it automatically pauses its approval timeout.
- **Scoped Supervisor Bots** — Sub-agents report to their supervising Bot first. Within a budget and capability envelope you authorize upfront, a Supervisor Bot can clear routine sub-task requests while escalating boundary-crossing actions (such as external writes or protected branch merges) to you.
- **Presence Modes & Emergency Stop** — Switch between **Active** (quiet mobile pushes while you are at your desk), **Quiet** (bundled periodic summaries), and **AFK** (capped away-mode budgets with a concise **Return Brief** when you get back). Trigger **Emergency Stop (`ESTOP`)** anytime to stop a single Goal or an entire Space. Sei blocks new dispatch and holds outbound writes at once, asks each running agent to stop, and freezes any agent that does not confirm. A local command that is already running can still reach a remote system before it is frozen.
- **Organized at 100+ Agents** — Group Sessions and Bots into project folders, collapse them, or switch to a compact tree. Scheduled Bot runs fold into one stream by default with one-click bulk archive, and your tab and workspace layout syncs across paired devices.
- **One Tree per Workflow** — Every delegated child, local or remote, appears in one visible tree under its parent Goal or Bot, with its phase, status, and answer. Stop, pause, or cancel a whole work subtree in one action without disrupting a shared specialist Bot's tasks in other projects.

### Approvals on the Move

On mobile, press and hold to speak into the **Intent Bar**, and answer low-risk approval cards straight from your lock screen or Apple Watch. High-impact actions such as **Approve & Merge** still require you to unlock the app with biometrics.

---

## Tasks

**Tasks** brings all four kinds of work into one unified view so you never have to juggle separate task boards, cron tabs, and issue trackers:

| Kind | What it is for |
|---|---|
| **Direct** | Ad-hoc tasks you assign to an agent or Bot right now |
| **Tracked** | Items synced from GitHub Issues, PRs, Linear, or external email |
| **Triggered** | Recurring or event-driven jobs (schedules, PR updates, CI failures, Slack, webhooks) |
| **Goal** | Multi-step, long-running objectives an agent plans, verifies, and advances across runs |

### Views Inside Tasks

Switch tabs at the top of **Tasks** depending on how you want to inspect work:

- **Board** — Live five-column flow: **Waiting · Running · Scheduled/Triggered · Review · Done**.
- **Goals** — Track multi-step objectives, milestones, and verification progress. Durable Goals survive restarts and sleep across hours or days with zero idle memory overhead, automatically halting if a step hits repeated crashes.
- **Trackers** — Filter synced work across GitHub, Linear, and email queues.

### Verification Beyond Code

Independent read-only review works for both code changes and non-code deliverables such as reports, plans, and audits:

- **Clear deliverable lifecycle** — Deliverables advance from `staged` (working draft) to `frozen/submitted` (immutable snapshot for verification and review), then `verified` or `rejected`, and finally `published`. Reviewers inspect frozen snapshots rather than mutable drafts.
- **Multiple check types** — Pair tasks with shell commands, structured schema checks, citation grounding, or rubric-based review by an independent evaluator.
- **Mechanical citation grounding** — Before review, Sei checks deterministically that every cited file was read in full during the same run and still matches its content hash. Clipped reads are marked unverifiable rather than passed, and plain-text claims never count as proof.
- **Cross-Run Goal Acceptance Manifests** — Because a Goal coordinates multiple child tasks across projects rather than running as a single leaf, Goal-level acceptance freezes an immutable manifest mapping each Goal criterion to pinned member task proofs and cross-project integration constraints. An independent read-only review checks the manifest as a whole; cancelled member tasks never count as satisfied without an explicit per-criterion waiver, empty Goals never auto-pass, and changing any pinned member automatically marks the manifest stale.
- **Revision-bound proofs** — Changing a deliverable automatically invalidates earlier verification results so stale checks never carry over.

### Parallel Merge Queues for Monorepos

When many agents modify the same repository in parallel, Sei coordinates landing without manual rebase storms:

- **Scoped Parallel Trains** — Changes touching disjoint packages or directories advance in parallel rather than blocking behind a single global queue.
- **Speculative Batching, Bisection & Fair Attribution** — Ready changes verify together in batches; if a batch check fails, Sei re-runs once to filter transient flakes, then bisects to isolate and evict only the failing change while letting healthy changes proceed. Only the confirmed offending change bears blame or bisection cost — two individually passing changes that conflict together are recorded as an integration conflict without penalizing either Bot.
- **Automated Conflict Recovery** — Generated files and package lockfiles (`Cargo.lock`, `pnpm-lock.yaml`, `uv.lock`, `go.sum`) settle automatically before any agent is woken; harder conflicts route back to the originating agent or a dedicated conflict-resolver before escalating to Feed.
- **Protected Branch Control** — Speculative checks run automatically, while landing to protected branches (`main`) waits for your batch approval card — or an explicit standing merge policy scoped to approved paths, passing checks, budget caps, and instant revocation.

Click any task card to zoom straight into the live workspace (**The Cockpit**) with its conversation, file diffs, terminal output, and checkpoints.
