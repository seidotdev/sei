# Triggers & Automations

> You can already [run a Task on a schedule](../cli/commands.md#scripting-mcp--acp), [take in messages from Telegram, Slack, Discord, Feishu, Lark and a mailbox](../cli/commands.md#channels), [run a Task for events from GitHub and other services](../cli/commands.md#events), and [keep watch over a Goal](#keep-watch-over-a-goal). Trigger files are a planned feature.

Automate recurring and event-driven engineering work directly from your repository. All triggered jobs appear in **Tasks** alongside your direct work, with full logs and Feed notifications.

## Run a Task on a schedule

```bash
sei tasks create --project <project-id> --no-review "Update the dependencies"
sei tasks schedule <task-id> --cron "0 3 * * 1-5"
```

Every run goes on in the same Session, so the agent knows what it did last time. Sei starts one run at a time and never catches up with a pile of missed ones: after your laptop slept, it makes up for the last time if that was within ten minutes, and notes the rest. Sei has to be running at that time; it stays up while a Task is scheduled.

If you set the schedule from a paired device and later revoke that device, the Task stops running by itself, and a card in `sei feed` asks whether it goes on. The same holds for Tasks that run when something happens, and for checks. A run that is under way is finished.

## Run a Task when something happens

```bash
sei tasks create --project <project-id> --no-review "Find out why the check failed and suggest a fix"
sei tasks schedule <task-id> --on <channel-id> --event check_run.completed --match check_run.conclusion=failure
```

Ten pushes in a minute make one run. What strangers and forks do is only suggested to you. [How to connect GitHub or another service](../cli/commands.md#events).

## Keep watch over a Goal

A check looks regularly whether a Goal needs something new. It changes nothing itself: all that comes of it is a suggestion.

```bash
sei bot set <project-bot> --harness codex
sei tasks create --project <project-id> --kind check --goal <goal-id> --objective "Does a finished Task leave something undone?" "Loose ends"
sei tasks schedule <check-id> --cron "0 9 * * 1-5"
sei tasks run <check-id>          # look now
```

At each time Sei asks the model of the Bot that leads the Goal, apart from the Bot's conversation, whether there is anything to do. It is shown the Bot's instructions and notes, how the Tasks of the Goal stand, and the end of the conversation, and it has no tools. If there is nothing to do, the look is over, and the conversation stays as it is. If there is, or if the model cannot tell, Sei wakes the Bot itself, and the Bot suggests what is missing. Use one check for each question. Only one look is taken at a time. Whatever comes up during it makes one more look afterwards, not a pile of them. If nobody saw how a look ended, for example because the machine went down, Sei asks you before that check looks again.

If you give the Goal to [another Bot](bots-and-sessions.md#hand-work-to-another-bot), that one looks from then on, in the checks that are there and in new ones. It has to work in the project of the check. Otherwise Sei says so, and nobody looks. Nobody looks either in a check that an earlier version of Sei made for another Bot than the one that leads its Goal. `sei tasks board` says so for each one, and you cancel it and make it again.

What a look costs counts toward the budget of the Goal.

### When a check reads what others write

Tickets, release pages and comments may be written by people you do not know, who may try to give your agents orders. So a check that reads them never shows them to your Bot:

```bash
sei project outbound <project-id> --allow "svc:tickets:/open?sort=new"
sei tasks create --project <project-id> --kind check --goal <goal-id> --read "tickets:/open?sort=new" --objective "Which tickets need work?" "Tickets"
```

1. Sei reads exactly that address with [a credential that stays with Sei](../cli/commands.md#credentials-that-sei-keeps). If the answer is the same as last time, the look is over and no model is asked.
2. One model without any tool reads it, and hands on only short facts in fixed fields.
3. Another one, also without tools, sees only these facts and the Goal's Tasks, and suggests what to do.

What comes of it is marked as written by somebody outside. It runs only in a sandbox, and your Bot sees that it exists but not what it says. The second model also sees what your Bot is for (`--specialty`), and leaves out what does not belong to that. A page may be 128 KiB at most.

### What a suggestion becomes

- **It waits for you** in `sei feed list`. Approving it starts it, under the same ID.
- **The same work is suggested once.** It is the same if it is about the same thing, in the same version, with the same to be done. Then Sei only counts how often it came up, also if you rejected it. A new version of something you rejected is suggested again, and its card says what you rejected and when. Work that merely sounds alike is a suggestion of its own.
- **A Goal has room for five suggestions and five open Tasks.** `sei tasks update <goal-id> --max-drafts <N> --max-open <N>` changes that. When there is no room, the check leaves the rest and looks at it again later. A Task takes one place however often it runs or is split up, and one that repeats gives its place back between runs.
- **You can let a check start what it suggests**, with `sei tasks allow <check-id> --days 30`. This holds for new suggestions only, never for one that waits already. A new version of something you rejected still waits for you, and so does a suggestion that does not name its version. If one cannot start, its card says why. If you change what the check looks for, or when it looks, you have to allow it again, also if it only looks at 10 o'clock instead of 9. Changing it back does not bring the permission back.

- **A suggestion that nobody answers for two weeks is set aside**, so that it does not take the place of a new one. That is not a rejection. `sei tasks goals` says how many there are, `sei tasks board` shows them as parked, and approving one, or `sei tasks resume <task-id>`, takes it up again. An urgent one stays, and so does one that another Task waits for.

### How a check does over time

`sei tasks board` shows for each check how many suggestions it made, and how many of them you approved, you rejected, and were done well. If two checks came upon the same work, it counts for both. If you change what the check looks for, the count starts over, and `--json` still has the earlier ones under `before`.

Only you can let a check do more. To do less, Sei does not ask:

| What happened | What Sei does |
|---|---|
| Five suggestions in a row were approved and done well | The board says once that you can let the check start its suggestions by itself. Nothing changes until you do. `sei tasks allow <check-id> --off` ends the question |
| You rejected five in a row | The check still looks, but suggests nothing. Its last look lists what it would have suggested. If harm is done unless somebody hears of it within a day, it is suggested all the same |
| You let it start by itself, and three in a row failed their check or a review | You are asked about each one again. Your permission is held back, not withdrawn |

You read about the last two once, in a card that does not count as waiting for you. `sei tasks resume <check-id>` undoes either, and the count in a row starts over. A run that failed because a service was down, a limit was reached, or you stopped it does not count, and neither does a suggestion that you did not answer.

### If a check finds nothing

You hear nothing then. Sei takes that for an answer only if this very look ended well, nothing ended after it began, and no failed run of the Goal is still open. Otherwise the Bot looks itself, or once more. `sei tasks board` tells you when it last looked.

### If a check keeps failing

A page that does not answer, or an answer that makes no sense, is a failed look. After five in a row the check stops and asks for you in `sei feed list`, with the reason. A look that ended because your quota was used up, or because the machine slept, does not count. Answer that card with `look`, or use `sei tasks run <check-id>`, to have it look once more. If that works, its times count again. Another schedule or another text does not start the count over.

### End the watch

A Goal that you made with `--ongoing` goes on until you end it. One without it ends when all of its Tasks are over and [you complete it](feed-and-tasks.md#complete-a-goal). `sei tasks edit <goal-id> --ongoing on` or `off` changes that later; the Goal keeps its Tasks, its budget and what you rejected.

A Goal that ends cannot be completed while something in it still watches. Decide what becomes of that first. The first two [show you what they would bring](feed-and-tasks.md#look-before-you-move-work) and do it when you add `--seen <code>`:

- **A check:** `sei tasks update <check-id> --goal <other-goal-id>` has it watch for another open Goal, with the Bot of that one. It keeps its times, what it saw last and what is still to be looked at, and what you rejected is not suggested again. It cannot leave a Goal that is stopped, and from one with a budget only with a budget of its own.
- **A Goal without an end that is a part of this one:** `sei tasks update <goal-id> --no-goal` lets it go on by itself, with the same ID, Tasks and history. If what it is a part of has a budget, give it one of its own first. While that is stopped, it cannot leave it.
- **Neither is needed any more:** `sei tasks end <goal-id>`, or `sei tasks cancel <check-id>` for one check.

If a check could start its suggestions without asking, that ends when it moves. Allow it again if you still want it.

`sei tasks end <goal-id>` stops the checks and schedules of a Goal. Open suggestions can no longer be approved. Work that you approved is still finished, and may be split up, but nothing new can be added to the Goal. If something else turns out to be necessary first, change what the Task delivers or cancel it.

## Supported Trigger Sources

- **Schedules** — Cron expressions, fixed intervals, or one-time future runs
- **GitHub** — Pull requests, review comments, push events, and CI workflow failures
- **Slack & Discord** — Mentions, channel messages, or slash commands (works behind NAT without exposing a public URL via Socket Mode / Gateway)
- **Feishu / Lark** — Messages over the platform's event stream (also works behind NAT)
- **Telegram & Email** — Incoming messages routed to a designated Bot
- **Webhooks** — Custom HTTP triggers from external services. A home machine without a public IP needs [a public HTTPS address](../cli/commands.md#events) for them.

To control which events wake a Bot and which are only stored as context, see [When a Bot Wakes Up](./bots-and-sessions.md#when-a-bot-wakes-up).

## Defining Triggers in Your Repository (planned)

This is not built yet. Until then, use [events](../cli/commands.md#events) and [schedules](../cli/commands.md#scripting-mcp--acp).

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
- **Webhook Flood & Replay Protection**: Webhook endpoints run on a dedicated isolated ingress that verifies HMAC-SHA256 signatures and timestamp windows before parsing payloads, deduplicates deliveries across a 7-day rolling window, and coalesces event bursts server-side so rapid pushes do not trigger runaway runs.
- **Logical Session Continuity & Split Deduplication**: Recurring scheduled tasks keep one logical Session identity and authorization boundary across runs (and use Context Reset whenever a clean model context is needed). Inbound event wakes and outbound side effects use separate deduplication keys so overlapping subscriptions preserve audit trails without ever sending duplicate replies or actions.
- **Loop & Rate-Limit Protection**: Sei automatically drops bot self-echoes, prevents unapproved external bots from reopening closed tasks, caps bot-to-bot ping-pong exchanges, and dispatches replies through per-channel rate-limit queues so a rate limit on one channel never stalls others.

## Need Help?

If a trigger did not fire as expected, check [Troubleshooting Triggers](../troubleshooting/index.md#why-did-my-trigger-not-run).
