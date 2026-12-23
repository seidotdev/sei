# Triggers & Automations

> You can already [run a Task on a schedule](../cli/commands.md#scripting-mcp--acp). Goal checks, events from other services and trigger files are planned features.

Automate recurring and event-driven engineering work directly from your repository. All triggered jobs appear in **Tasks** alongside your direct work, with full logs and Feed notifications.

## Run a Task on a schedule

```bash
sei tasks create --project <project-id> --no-review "Update the dependencies"
sei tasks schedule <task-id> --cron "0 3 * * 1-5"
```

Every run goes on in the same Session, so the agent knows what it did last time. Sei starts one run at a time and never catches up with a pile of missed ones: after your laptop slept, it makes up for the last time if that was within ten minutes, and notes the rest. Sei has to be running at that time; it stays up while a Task is scheduled.

## Keep watch over a Goal

Use one scheduled or event-driven task per check. For example, check the documentation every morning and again after each release. Each check wakes the responsible Bot, records evidence, and accounts for every model call idempotently toward the Goal's cumulative budget (missing usage after a crash is flagged as partial without locking remaining budget). Each check stands on its own under a Goal. It takes no delivery slot, has no parent or subtasks, and cannot participate in delivery dependencies. Checks persist their active watch state so interrupted rounds recover on restart, overlapping triggers coalesce into at most one follow-up check, and stalled checks surface a recovery card. For an approved external source, Sei checks metadata first. An isolated read-only Session summarizes new content. A separate read-only Session proposes work. Your Bot’s private conversation receives only the card ID and metadata.

### What happens when you edit a check?

By default, proposals wait for you. You can grant standing approval for new proposals from a specific check. Before you save an edit, Sei shows whether that approval will carry over.

- Changing only the display name or moving a daily check from 9 a.m. to 10 a.m. in the same time zone keeps its approval status. Sei must be able to verify that the frequency stays the same.
- Other changes, including a different source, filter, prompt, action, frequency, Bot or model, require fresh approval for automation. Saving the edit revokes the previous grant. Undoing the edit does not restore it.

New approval never applies retroactively to waiting drafts. If you rejected the same work, Sei can bring it back only with material new evidence and must ask you again. Approving work does not authorize a new data source, execution or an external message. Sei checks permissions again before starting queued work.

A new finding can become a draft task. Approval keeps the same task ID. A Session starts work only after admission. By default, each Goal has five pending proposals and five open delivery tasks. You can change either limit. Each open root task uses one slot, including while queued, blocked, paused or awaiting review. Subtasks and retries share its slot. Recurring deliveries release their slot between runs. When a limit is full, Sei keeps the evidence for reassessment.

If the last slot would block a prerequisite, [review the dependency before approving work](./feed-and-tasks.md#when-a-task-is-waiting-for-another-task). Sei never raises a limit or moves work to a different Goal automatically.

Stopping a watch stops future checks and scheduled runs. Work already admitted can finish within its original scope. If it needs a new independent prerequisite in that Goal, use an existing verified result, revise the delivery or cancel the affected work. Splitting the work into subtasks cannot expand its scope.

## Supported Trigger Sources

- **Schedules** — Cron expressions, fixed intervals, or one-time future runs
- **GitHub** — Pull requests, review comments, push events, and CI workflow failures
- **Slack & Discord** — Mentions, channel messages, or slash commands (works behind NAT without exposing a public URL via Socket Mode / Gateway)
- **Feishu / Lark** — Messages over the platform's event stream (also works behind NAT)
- **Telegram & Email** — Incoming messages routed to a designated Bot
- **Webhooks** — Custom HTTP triggers from external services. A home machine without a public IP can receive webhooks through your self-hosted relay (see [Relay](../relay.md#receiving-webhooks-behind-nat)).

To control which events wake a Bot and which are only stored as context, see [When a Bot Wakes Up](./bots-and-sessions.md#when-a-bot-wakes-up).

## Defining Triggers in Your Repository

Initialize a starter trigger file in any Git repository:

```bash
sei triggers init
```

This creates `.sei/triggers/*.yml`. Here is an example trigger that investigates failed CI checks on pull requests:

```yaml
name: ci-failure-triage
on:
  github:
    events: [check_run.completed]
    conclusion: failure
run:
  bot: triage-bot
  tools:
    - github.read_pr
    - github.comment_pr
  prompt: |
    Inspect the failed check logs, summarize the root cause,
    and post a proposed fix card to Feed for approval.
```

Deploy or export trigger configurations with:

```bash
sei triggers deploy
sei triggers export
```

## Safe by Default & Storm-Proof at Scale

Repository-supplied triggers are **disabled by default** when you open an untrusted repository. Review and enable them explicitly in **Tasks › Triggered** (or via `sei triggers enable <name>`) before they can run.

- **Scoped Tool & Token Access**: Each trigger run receives only the tools listed in `run.tools` and short-lived scoped tokens (such as 1-hour GitHub App tokens kept in the daemon vault and revoked automatically when the job finishes).
- **Per-Message Sender Verification**: Sender permissions are evaluated on every incoming message (unauthenticated email senders default to untrusted) — messages from unverified users never spawn local processes and are captured only as intake metadata or pending review cards awaiting your approval, never inheriting elevated thread permissions.
- **Webhook Flood & Replay Protection**: Public webhook endpoints (`--public-url`) run on a dedicated isolated ingress that verifies HMAC-SHA256 signatures and timestamp windows before parsing payloads, deduplicates deliveries across a 7-day rolling window, and coalesces event bursts server-side so rapid pushes do not trigger runaway runs.
- **Logical Session Continuity & Split Deduplication**: Recurring scheduled tasks keep one logical Session identity and authorization boundary across runs (and use Context Reset whenever a clean model context is needed). Inbound event wakes and outbound side effects use separate deduplication keys so overlapping subscriptions preserve audit trails without ever sending duplicate replies or actions.
- **Loop & Rate-Limit Protection**: Sei automatically drops bot self-echoes, prevents unapproved external bots from reopening closed tasks, caps bot-to-bot ping-pong exchanges, and dispatches replies through per-channel rate-limit queues so a rate limit on one channel never stalls others.

## Need Help?

If a trigger did not fire as expected, check [Troubleshooting Triggers](../troubleshooting/index.md#why-did-my-trigger-not-run).
