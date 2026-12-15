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
- **Safe Delivery Across Task Switches & Resets** — Queued messages remember the task they were sent for. If the Session switches tasks, resets context, or rewinds before delivery, pending items pause so you can confirm or discard them instead of silently hitting the wrong task; late updates for an inactive task stay in that task's record without interrupting unrelated work.

## Bots (Persistent)

A **Bot** is a long-running, named agent with its own identity, instructions, memory, and schedule. Use Bots for ongoing responsibilities:

- **Code Reviewer Bot** — Watches new PRs and posts structured review summaries to your Feed.
- **Triage Bot** — Monitors incoming GitHub issues or CI failures and opens draft fixes.
- **Release Bot** — Prepares changelogs, runs release checks, and asks for your approval before publishing.

Bots can spin up disposable Sessions whenever they need parallel sub-tasks executed, then report concise results back to you in **Feed**. A Bot can also hand a child task to another project; the child always gets the same or fewer permissions than its parent.

- **Private Primary Chat, Zero-Auto-Reply External Threads & Single-Project Specialist Bots** — A Bot's continuous primary conversation stays private to the Space owner, never replies directly to external channels, never blocks on in-turn interactive questions, and prioritizes owner messages ahead of background wakes. Slack, GitHub, Discord, Telegram, and Feishu threads are permanently **intake-only / propose-only with zero automatic replies**: they cannot read the Bot's owner chat, hold no owner write tools, never write to Bot long-term memory, truncate thread history at the current message timestamp, send metadata-only inbound notifications to the Bot's owner chat, and queue any requested action or external reply as a draft Task for explicit owner approval in Deck before sending through idempotent delivery receipts. Untrusted external senders are recorded as intake summaries or pending review cards without spawning any agent process until microVM isolation is available. Each specialist Bot binds to one Project and one trust domain; only the Space Coordinator spans projects, reading structured summaries rather than raw source files and never replying directly to external channels.
- **Creating Bots Alongside Existing Sessions** — Bots are always created explicitly as new persistent agents rather than converted from an existing Session. When a new Bot needs context from an earlier Session, reference that Session directly (`@session[...]`) while keeping the original Session's ID, history, and task bindings intact.
- **Fair Execution Across Bots** — Each Bot has an active-Session cap with round-robin scheduling so one busy Bot fanning out sub-tasks cannot starve interactive work or other Bots in your Space.
- **Scoped Pause & Cancel** — Pausing, cancelling, or archiving a Goal or Task follows the work graph (`Goal → Tasks → delegated Sessions`) and never interrupts a Bot's unrelated work.

### Graduated Autonomy (Bound to Bot, Scope, and Model)

Bots start in propose-first mode: they create draft tasks for your approval before acting. Over time, you can grant standing approval for specific scopes without handing over blanket autonomy:

- **Bound to Bot, scope, and model** — Every standing approval applies only to the specific Bot, project scope, and model you authorized.
- **No silent trust transfer across models** — Switching a Bot to a different model automatically returns that scope to propose-first approval until you explicitly re-approve it.
- **Instant fallback** — A severe rejection, post-merge revert, policy violation, or emergency stop immediately returns that scope to manual approval.

### When a Bot Wakes Up

Storing an event and waking a Bot are separate choices. For each source a Bot listens to, you decide which events to keep as context and when they wake the Bot:

- **Immediate** — Wake on every matching event.
- **Windowed** — Collect events and wake once per time window.
- **Record only** — Keep the event as searchable context without waking the Bot.

Each wake includes short summaries of the top new items, not just an unread count. Before starting a turn, Sei re-checks the trigger condition against current state: if the item was already handled, superseded by the agent's own push, or archived/deleted, the stale wake is discarded without spending tokens. Watchers also treat merge-queue removal, superseded check runs, and target deletion as terminal states so a Bot never waits forever, and changes to a Bot's configured provider or model apply on its next admitted turn. A Bot never handles the same event twice, even when two subscriptions deliver it, and your own actions (such as approving the Bot's pull request) do not wake it again. If a watcher keeps failing, it pauses and posts a Feed card instead of waking the Bot in a loop.

## Switching Agents, Deliverables & Rewinding Safely

- **Switch providers mid-conversation (Interactive Sessions & Bot Primary Chats)**: Start a plan with one coding agent and hand implementation or review to another at a clean turn boundary without losing context. Delegated short-lived Sessions stay on a single active provider thread by default and use Context Reset or a new Run when changing models.
- **Three-State Deliverables, Clean Context Reset & Separate Action Receipts**: Work deliverables (patches, reports, documents, or screenshots) live independently of short-lived Sessions and move through three explicit states: **`draft` → `submitted` → `verified / rejected`**. Resetting a stuck Session's context carries forward only the task definition, acceptance criteria, and verified authorized deliverables — never drafts or stale chat history. Non-rollback external side effects (such as sent emails, webhooks, or payments) are tracked separately as **Receipts** rather than recoverable checkpoints.
- **Fork & Rewind (Git and Plain Folders)**: Branch a conversation from any earlier turn or restore recoverable workspace **Checkpoints** with one click in both Git repositories and plain non-Git folders (using content-addressed snapshots without adding a hidden `.git` folder). Deleting a source Session preserves branch-point checkpoints for as long as any live fork still depends on them. Sei checks for outside edits before restoring — recovering into a separate worktree or side folder if someone else modified files. For ACP agents without native message truncation, Sei restores files from its own snapshot and rebuilds the conversation cleanly with a clear replay label.
- **Safe Destructive Cleanup**: Before archiving, deleting a workspace or worktree, or running post-merge cleanup, Sei builds a loss manifest (uncommitted edits, unpushed commits, references from other workspaces or live forks, or running agents). If anything would be lost, cleanup pauses and asks for your approval instead of deleting silently. Every cleanup records the verified actor and reason (unattributed requests are rejected), and any directory whose ownership cannot be verified is quarantined for your review rather than blocking deletion or risking accidental removal.

## Memory & Shared Learnings

- **Versioned Working Memory**: Each Bot's persona (`SOUL`) and working memory (`MEMORY`) are versioned, token-budgeted, synced across high-availability deployments, and included in Space backups. Only the Space Owner (or an approved proposal) can modify a Bot's `SOUL`, while scheduled memory tidying keeps notes concise without silently dropping owner rules.
- **Dead-End Ledger**: Verified failed-approach notes can be shared across parallel agents so a dead end discovered by one agent immediately prevents sibling agents from repeating the same mistake, and entries mark themselves stale automatically when the underlying files or dependencies change.
- **Protected Against Poisoning**: Untrusted external messages and pull requests are structurally prevented from writing to shared Bot memory or learnings.

## Budgets, Quotas & Smart Model Routing

- **Observe & Admission Budget Caps**: Sei tracks per-window API spend and in-flight estimates with atomic admission cutoffs across daily, per-Bot, and per-task budgets. When a crash leaves an in-flight call unsettled, Sei marks that window explicitly as partial rather than hiding or zeroing the unknown cost.
- **Multi-Lane Quota Pools**: Combine personal provider subscriptions, shared team API key pools, and self-hosted local or LAN GPU servers in one workspace. Sei preserves prompt caches via sticky account routing, fails over seamlessly before the first token on transient errors, and pauses background work when subscription headroom drops below 20% so your interactive sessions stay responsive.
- **Heterogeneous Routing & Independent Review**: Route routine exploration, triage, and summaries to fast or self-hosted models while reserving flagship models for architecture, complex debugging, and independent cross-provider review. Repeated failures automatically escalate to a stronger model tier rather than looping endlessly.
- **Pin Accounts per Project or Bot**: Assign a specific account to a project or Bot (for example, work and personal), so several accounts run in parallel without switching.
- **Cache-Aware, Same-Model Account Failover**: Switching accounts or models mid-session discards the prompt cache. When a quota resets soon, Sei waits for the reset instead of switching. Automatic pre-first-token failover only rotates between authorized sibling accounts of the same model and data destination — it never switches models silently. When a session does fail over to a sibling account, it returns to the original account at the next clean turn after the reset. Sei also checks quota headroom before starting delegated work.
- **Paced Resume**: When a quota resets, paused agents resume gradually in priority order, so they do not use up the new window in minutes.
- **No Silent Downgrades**: Sei checks which models and reasoning levels each CLI version and account supports. If it ever falls back to a different model or a lower reasoning level, you see a Feed notice and a permanent record.
- **Context Window Cap**: Set a soft context limit per Session or Bot (for example, 200K tokens) to compact or roll over before a long-context pricing tier applies.
- **Retries Never Double-Bill**: Retrying a launch that may already have started returns the original run instead of starting a second paid one.
