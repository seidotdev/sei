# Sessions & Bots

Sei gives you two ways to work with AI agents, built on the same workspace and history model:

## Sessions (Disposable)

Use a **Session** for focused, one-off tasks:

- Fixing a bug or implementing a single pull request
- Exploring a codebase or prototyping an idea
- Running a quick code review or migration

When a Session finishes, its full history and Git checkpoints remain searchable, while its background process unloads automatically to keep your machine fast and light.

### Lightweight Modes

- **Side Chat (`/btw`)** — Ask a quick read-only question beside a running Session without adding anything to its history. If the question grows into real work, promote it to a fork in one click.
- **Temporary Session** — Lives in memory only and leaves no history, search entries, or memory behind when you close it, unless you choose **Save to Space**.
- **Scratch Session** — Start a chat in one click in your Space's built-in **Scratch** workspace, with no Git repository needed.

### Steering a Running Agent

- **Steer** adds guidance that the agent picks up at its next safe turn. It never stops a running command.
- **Interrupt** stops the current turn or tool call. You must choose it explicitly.
- While an agent waits for your answer to a question or approval, new messages and child results queue up and arrive after you answer, so they never break the prompt.
- **Safe Delivery Across Task Switches & Resets** — Queued messages bind to the active task, run, and context generation captured when they were sent. If the Session switches tasks, resets context, or rewinds before delivery, your UI steer pauses and asks you to confirm instead of silently disappearing or hitting the wrong task; automated steers are quarantined with an audit entry; and late child callbacks land in the original task's record without interrupting unrelated work.

## Bots (Persistent)

A **Bot** is a long-running, named agent with its own identity, instructions, memory, and schedule. Use Bots for ongoing responsibilities:

- **Code Reviewer Bot** — Watches new PRs and posts structured review summaries to your Feed.
- **Triage Bot** — Monitors incoming GitHub issues or CI failures and opens draft fixes.
- **Release Bot** — Prepares changelogs, runs release checks, and asks for your approval before publishing.

Bots can spin up disposable Sessions whenever they need parallel sub-tasks executed, then report concise results back to you in **Feed**. A Bot can also hand a child task to another project; the child always gets the same or fewer permissions than its parent.

- **Promoting a Session to a Bot** — Promoting a saved Session always creates a **new Bot** that adopts and manages the original Session (never changing the Session's own identity in place), so the Session keeps its ID, history, and any existing or scheduled task bindings cleanly intact.
- **Fair Execution Across Bots** — Interactive Sessions keep reserved capacity, while each Bot has a fair active-leaf execution cap so one busy Bot fanning out sub-tasks or races cannot starve other Bots in your Space (with an explicit owner priority boost for urgent incidents).
- **Scoped Pause & Cancel** — Pausing, cancelling, or archiving a Goal or Task follows the work graph (`Goal → Tasks → delegated Sessions`) and never interrupts a shared specialist Bot's unrelated work in another project.

### Graduated Autonomy (Earned Per Scope and Model)

Bots start in propose-first mode: they present suggested tasks for your approval before acting. Over time, you can grant standing approval for specific scopes without handing over blanket autonomy:

- **Scoped by execution path** — Track record is separated by project, action type, risk level, and model tier. High volume on low-risk tasks never earns approval for high-risk actions, and autonomous runs do not earn their own promotion credits.
- **No silent trust transfer across models** — Switching a Bot to a different model never silently inherits the old model's standing approval. When a new model ships, Sei can run offline shadow replay against your scope's independent holdout cases and send a one-click transfer card if there are zero regressions.
- **Slow to promote, instant to fall back** — Moving up requires verified outcomes over time and your explicit sign-off. A severe rejection, post-merge revert, policy violation, or emergency stop immediately returns that scope to manual approval.

### When a Bot Wakes Up

Storing an event and waking a Bot are separate choices. For each source a Bot listens to, you decide which events to keep as context and when they wake the Bot:

- **Immediate** — Wake on every matching event.
- **Windowed** — Collect events and wake once per time window.
- **Record only** — Keep the event as searchable context without waking the Bot.

Each wake includes short summaries of the top new items, not just an unread count. A Bot never handles the same event twice, even when two subscriptions deliver it, and your own actions (such as approving the Bot's pull request) do not wake it again. If a watcher keeps failing, it pauses and posts a Feed card instead of waking the Bot in a loop.

## Switching Agents, Deliverables & Rewinding Safely

- **Switch providers mid-conversation (Interactive Sessions & Bot Primary Chats)**: Start a plan with one coding agent and hand implementation or review to another at a clean turn boundary without losing context. Delegated short-lived Sessions do not hot-switch providers mid-run (preserving prompt caches, model-scoped autonomy, and independent review isolation); instead they rotate approved sibling accounts, wait for quota reset, or start a clean Context Reset carrying verified deliverables and worktree diffs.
- **Four-State Deliverables, Clean Context Reset & Separate Action Receipts**: Work deliverables (patches, reports, documents, or screenshots) live independently of short-lived Sessions and move through four explicit states: **`staged` → `frozen/submitted` → `verified / rejected` → `published`**. Resetting a stuck Session's context carries forward only the task definition, acceptance criteria, and verified or published authorized deliverables — never drafts or stale chat history. Non-rollback external side effects (such as sent emails, webhooks, or payments) are tracked separately as **Receipts** rather than recoverable checkpoints.
- **Fork & Rewind (Git and Plain Folders)**: Branch a conversation from any earlier turn or restore recoverable workspace **Checkpoints** with one click in both Git repositories and plain non-Git folders (using content-addressed snapshots without adding a hidden `.git` folder). Deleting a source Session preserves branch-point checkpoints for as long as any live fork still depends on them. Sei previews the restore and checks twice for outside edits — recovering into a separate worktree or side folder if someone else modified files. For ACP agents without native message truncation, Sei restores files from its own snapshot and rebuilds the conversation cleanly with a clear replay label.

## Memory & Shared Learnings

- **Versioned Working Memory & Shared Playbooks**: Each Bot's persona (`SOUL`) and working memory (`MEMORY`) are versioned, token-budgeted, synced across high-availability deployments, and included in Space backups. Space- and Goal-level **Playbooks** (planned) hold versioned shared rules with optimistic conflict checks; only the Space Owner (or an approved evolution proposal) can modify a Bot's `SOUL` or Playbook rules, while scheduled memory tidying keeps notes concise without silently dropping owner rules.
- **Evidence-Only Findings & Dead-End Ledger**: Verified project findings and failed-approach notes can be shared across parallel agents so a dead end discovered by one agent immediately prevents sibling agents from repeating the same mistake. Findings are strictly framed as read-only evidence to weigh — never as instructions or permissions — and dead-end entries mark themselves stale automatically when the underlying files or dependencies change.
- **Protected Against Poisoning**: Untrusted external messages and pull requests are structurally prevented from writing to shared Bot memory or learnings, and memory provenance is stamped by Sei from the real triggering message rather than an agent's self-report.

## Budgets, Quotas & Smart Model Routing

- **Pre-Turn Budget Reservations**: Sei reserves estimated spend before dispatching turns and settles actual usage when each turn completes, preventing concurrent agent bursts from blowing past per-task, per-Goal, or daily budgets.
- **Multi-Lane Quota Pools**: Combine personal provider subscriptions, shared team API key pools, and self-hosted local or LAN GPU servers in one workspace. Sei preserves prompt caches via sticky account routing, fails over seamlessly before the first token on transient errors, and pauses background work when subscription headroom drops below 20% so your interactive sessions stay responsive.
- **Heterogeneous Routing & Independent Review**: Route routine exploration, triage, and summaries to fast or self-hosted models while reserving flagship models for architecture, complex debugging, and independent cross-provider review. Repeated failures automatically escalate to a stronger model tier rather than looping endlessly.
- **Pin Accounts per Project or Bot**: Assign a specific account to a project or Bot (for example, work and personal), so several accounts run in parallel without switching.
- **Cache-Aware, Authorization-Bound Failover**: Switching accounts or models mid-session discards the prompt cache. When a quota resets soon, Sei waits for the reset instead of switching. Automatic pre-first-token failover only rotates within your authorized equivalent route set (same provider, model, reasoning level, and approved accounts); for high-risk scopes, crossing outside approved routes waits for reset or asks for your approval rather than switching silently. When a session does fail over within an eligible set, it returns to the original account at the next clean turn after the reset. Sei also checks quota headroom before starting delegated work.
- **Paced Resume**: When a quota resets, paused agents resume gradually in priority order, so they do not use up the new window in minutes.
- **No Silent Downgrades**: Sei checks which models and reasoning levels each CLI version and account supports. If it ever falls back to a different model or a lower reasoning level, you see a Feed notice and a permanent record.
- **Context Window Cap**: Set a soft context limit per Session or Bot (for example, 200K tokens) to compact or roll over before a long-context pricing tier applies.
- **Retries Never Double-Bill**: Retrying a launch that may already have started returns the original run instead of starting a second paid one.
