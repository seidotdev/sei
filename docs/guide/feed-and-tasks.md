# Feed & Tasks

> The Feed in the apps, merge approvals and presence modes are planned. In the CLI, [`sei feed`](../cli/commands.md#what-waits-for-you) shows and answers what waits for you now.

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

- **Scoped Pre-Authorized Host Firewall** — Sub-agents report to their supervising Bot first. Within a budget and capability envelope you authorize upfront, routine in-turn tool permissions are cleared deterministically by the host with zero model calls, while turn-boundary approval gates and boundary-crossing actions (such as external writes or protected branch merges) escalate to you.
- **Impact-Based Ordering & Bounded Top-K View** — Cards in **Needs You** sort by urgency and how many blocked agents they unblock, not raw arrival time, showing a bounded Top-K list so large runs never flood your inbox.
- **Presence Modes & Emergency Stop** — Switch between **Active** (quiet mobile pushes while you are at your desk), **Quiet** (bundled periodic summaries), and **AFK** (capped away-mode budgets with a concise **Return Brief** when you get back). Trigger an [emergency stop](../cli/commands.md#emergency-stop) anytime to stop a single Goal or an entire Space. Sei blocks new work and holds outside actions at once, asks each running agent to stop, and suspends the processes of one that does not answer. A command that is already running can still reach a remote system before it is suspended.
- **Organized at 100+ Agents** — The sidebar keeps **Bots** (`@sei` and your specialist Bots) at the top and **Projects** below (click any project to reach its dedicated Project Coordinator and expand its active delegated branches and Sessions), collapsible into a compact tree. Scheduled Bot runs fold into one stream by default with one-click bulk archive, and your tab and workspace layout syncs across paired devices.
- **Follow the work** — A Goal can group several task trees. Pause or cancel a branch without interrupting unrelated work handled by the same Bot. Feed groups related alerts while keeping each decision separate.

### Approvals on the Move

On mobile, press and hold to speak directly to **`@sei`** from the bottom dock (or press `⌘L` / `Ctrl+L` on desktop, and `⌘K` / `Ctrl+K` for quick search and navigation), and answer low-risk approval cards straight from your lock screen or Apple Watch. Eyes-free voice commands still wait for your approval before running, and high-impact actions such as **Approve & Merge** require unlocking the app with biometrics.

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
- **Goals** — Choose a finish condition or keep watch until you stop it. A Goal groups work across projects. Only ordinary tasks can have subtasks.
- **Trackers** — Filter synced work across GitHub, Linear, and email queues.

### Verification Beyond Code

Independent read-only review works for both code changes and non-code deliverables such as reports, plans, and audits:

- **Clear deliverable lifecycle** — Deliverables advance from `draft` (working output) to `submitted` (frozen snapshot for verification and review), then `verified` or `rejected`. Reviewers inspect submitted snapshots rather than mutable drafts, and Sei checks that the evidence still applies before delivery.
- **Multiple check types** — Pair tasks with shell commands, structured schema checks, or rubric-based review by an independent evaluator.
- **Goal-level acceptance** — A finite Goal needs at least one required delivery. All required deliveries must pass before independent review. Cancelled tasks and background checks do not count as successful deliveries.
- **Revision-bound proofs** — Changing a deliverable automatically invalidates earlier verification results so stale checks never carry over.

### Share results across tasks

A Task can learn what another one found, without knowing that the other one exists. Suppose one Task looks into timeouts, sees that SQLite holds its write lock too long, and then fails. A Task that tunes the database can still find that out.

Nothing is shared at first. Two switches belong to a project, and both have to be on:

```bash
sei project results <project-id> --share on   # Tasks made from now on share what they find
sei project results <project-id> --read on    # agents that work in this project may look
```

What is shared is short: a finding that an agent hands in while it works, and the start of the report when a Task is completed. Conversations, tool output, files and private questions are not. Known secrets are taken out before anything is kept.

- **Limits go down.** A Goal, a Task and what they hand in are never more open than what they belong to. To keep one back, use `sei tasks update <id> --share-results off`. Tasks from before the switch stay private, until you turn a single one on.
- **Work made of a stranger's message** is never shared and cannot read what others share. Nor can a Session that got a message from such work share anything.
- **One project at a time.** A Bot that works in several names the one it looks in, and needs each one's permission.
- **Taking it back works at once.** Turn a switch off, reject a result, or [erase](./security.md#purging) what it came of, and the next look no longer shows it, nor that something is missing. An agent that read it before still knows it.

Results are claims, not facts. Each says whether you confirmed it, and nobody else can: `sei results list <project-id>` shows them, `sei results verify` and `sei results reject` decide. An agent that disagrees hands in its own finding, and both then name each other. A finding can be corrected, which makes a new version. A Task that relies on a result names the exact version in its report, and that version can still be opened after a newer one came.

Seeing a result opens nothing else. It gives no right to the history or files of the Task it came of, wakes nobody, and approves nothing.

### Start a Goal from an existing task

Choose a standalone root task and create a Goal, or link the task to an existing Goal. The Goal has its own ID. The task keeps its ID, subtasks, Sessions and run history.

Sei checks the whole tree, including access, budget, available slots and Session context. Existing compatible Sessions become bound to the Goal immediately. New ones bind on first dispatch. A Session cannot switch Goals. Linking never shares private chats or grants permission. If any part is incompatible, the tree stays unchanged. You can choose which approved results to share separately.

### When a task is waiting for another task

> `sei tasks` has dependencies, drafts and Goal limits. Decision cards and verified results are planned: for now you accept a result with `sei tasks complete`, and `sei tasks goals` shows Tasks that wait for each other.

A task can wait for a draft in another Goal in the same Space. Each prerequisite needs a verified result. Linking tasks keeps their permissions, budgets and limits separate. Cancelling a task leaves the other Goal's work intact. If a prerequisite is cancelled or rejected without a usable result, review the blocked task and revise the plan.

Suppose a release needs a security review. If approving the release would take the last slot the review needs and nothing else can finish, Sei keeps the release in draft and shows you the review first.

If work has already started, check which tasks can finish independently. When one can free a slot, Sei waits. When none can, the Owner receives one decision card for the shared blocker. Check the affected Goals and task count. You can raise the limit, cancel specific work or revise the plan. Pausing a task keeps its slot. After you resolve the conflict, the review still needs its own approval and permission to run.

If you add the review after the build starts, you can keep the build. Sei checks current prerequisites before dispatch, retries, acceptance and irreversible actions such as pushing or publishing. Answering an approval request alone cannot release the build. If a service already accepted a request, Sei checks the original request and avoids resending it while the outcome is unknown.

### Retry or run again

A task can have only one open run. **Retry** is available only if the most recent run has a confirmed failure and its original inputs are still available. It reuses that run and its original inputs. **Run Again** starts a new run using the current task definition. Both actions keep the task’s original Session. Neither can start while a person holds the task, a stop is in effect, or the task has subtasks. If you purged required inputs, [check what you can still recover](./security.md#after-a-purge).

### Safe Local Landing & Forge Merge Queues

**Planned workflow.** A background task saves a separate, fixed version of its work. Open the task to inspect the changes and the target. Check these three results separately.

- **Verified** means the candidate passed its required checks.
- **Delivered** identifies the destination that accepted the change. A private integration line gives later tasks a shared starting point.
- **Applied** means the change reached your working copy. Background delivery leaves your branch, files and staged changes alone.

To bring a change into your working copy, review the full difference against your current branch and explicitly choose to apply it. Sei checks the branch, starting version, local changes, prerequisites, evidence and permission again. If it cannot confirm a safe update, it keeps the candidate for you to review later.

Local automatic integration requires permission and a private target that only Sei can update. If another task lands first, Sei checks the combined version before advancing the target. If that check fails, the task shows the failure alongside the original candidate's results. After an interruption, Sei checks what landed before trying again. If the result is uncertain, look for one decision in Feed for that target. Other targets can continue.

**Working on dependent changes.** Suppose one task adds a sign-in method and another builds the form that calls it. By default, the second task waits for integration and checks that the method is available. To start earlier, explicitly select a verified candidate as the starting version. The task needs its own permission to read and use that version. If the candidate changes or is withdrawn, Sei keeps the work and pauses delivery for review. The method must land separately before the form can land. Sei checks the combined result again, including whether the form would restore a withdrawn change.

- **Pull requests** — Permission to open a pull request does not authorize a merge. Even a passing review leaves this decision with you.
- **Automatic merges** — Joining a queue that can merge, enabling auto-merge, or updating a pull request that could merge automatically requires your approval or a matching standing merge policy. Sei checks the repository, target branch and reviewed revision again before submitting. If your host cannot enforce that revision, Sei leaves automatic merging off.
- **Revoking permission** — Sei stops new submissions and asks the host to cancel accepted work. It reports cancellation only after confirmation. A change may already have landed. While the outcome is unknown, Sei checks the original request and does not resend it.

Click any task card to zoom straight into the live workspace (**The Cockpit**) with its conversation, file diffs, terminal output, and checkpoints.
