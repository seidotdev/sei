# Feed & Tasks

> The Feed in the apps and merge approvals are planned. So are the phone apps; what brings [notices to a phone](../push.md) is there. In the CLI, [`sei feed`](../cli/commands.md#what-waits-for-you) shows and answers what waits for you now, and [`sei mode`](../cli/commands.md#when-sei-interrupts-you) says whether you are there.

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

### What a Task goes back to

A Task remembers what it was made for. `sei tasks origin <task-id>` shows it: the message in which you asked a Bot, the other Task that it came of, or the channel, program or plugin that brought it. A Bot can answer over several turns before it suggests something, so this is the message that asked for the work and not simply the last one. What you said later about the same Task is listed too. `sei tasks origin <event-id>` goes the other way, from a message to all that came of it.

- **Your own words.** A Bot can repeat in a Task what you said, word for word, and Sei refuses a quotation that is not in the conversation. It is part of the Task's text, so you see it on the card before you approve. The rest of the conversation stays where it is: the agent that gets the Task cannot read it.
- **Said later.** When you tell the Bot more about a Task, it can add those words to it. They count from the next run on, and nothing starts because of them.
- **Not known.** Of work from before Sei kept this, it says that nobody knows. It does not guess.

**What came of it** is shown where you asked. `sei logs @<bot>` lists under each of your messages the Tasks and Goals that go back to it, each with its state now and its newest report, also when the Bot answered long ago. This is read each time and never written into the conversation, so an old message always shows how things are today.

When such work is done, the Bot that asked for it says so. If no Bot will, for example since another one leads the Task by now, Sei adds a line of its own at the end of the conversation in which you asked. Work that ends within half a minute shares a line. No model reads it. You hear of each Task there once. Should you later reject its report, or a result that it was made from, one more line says that it does not hold any more. Nothing is started again or taken back because of that.

If you ask a Bot twice to be told of the same thing, you are told once.

If you [erase](./security.md#purging) the message, its words go from the Tasks that repeat them and from what their agents were given. Such a Task waits until you change its text, so that nobody works on without what you had asked for. A Task that only goes back to the message goes on.

### Go on after work is done

When you accept a Task, its Session has nothing left to do and takes no more input. What you accepted stays as it is. There are three ways to go on:

- **Ask about it.** `sei session send <session> --btw "<question>"` answers from the history and changes nothing.
- **Do the same once more.** `sei tasks run <task-id>` opens the Task again in its own Session. It is done again only when you accept what the new run brings; the earlier runs stay on record. Apart from you, only a [pull request that Sei follows](#pull-requests-that-agents-open) opens a Task again that is done.
- **Have something new done.** `sei session continue <session|task-id> "<what>"` makes a new Task, which names the earlier one. Add `--dry-run` to see first where it would go on.

A new Task goes on in the same Session, with what that knows and with its files, if both work towards the same open Goal and nothing speaks against it. Otherwise it gets a new Session, and Sei says why: another Bot leads the new work, the files were put away or are gone, the Session is at work on something else, or it holds what a stranger wrote. A new Session is given what the earlier Task was asked for and its report. If you have not delivered yet what that one left, the new one starts with those files. Use `--new-session` if you want a clean start.

Sei also takes a new Session if the old one would cost you a lot to go on with. A model reads everything that its Session holds at every step, and that is cheap only while the provider still remembers it. So after about an hour without a turn on Codex, or five minutes on another harness, and for a Session that holds more than 100,000 tokens, new work starts in a small Session of its own. Use `--same-session` if the new work needs all of what the old one knows. If that one cannot go on, Sei still takes a new one and says why.

`sei logs <session>` and `sei tasks origin <task-id>` name what came after.

You can still write to a Session while its Task is open. The Bot that leads the Task sees what you wrote there the next time that it looks at its work. It is not woken for it.

### Point at something in a list

When you write "do the second one", you mean the list that you were looking at. A client can send that list along with a message to a Bot, each entry with its ID and the version that you saw: `sei session send @<bot> --shown <id>@<version>,<id>@<version> "Do the second one"`. The Bot is told that order and which of the entries changed since or are gone, and is to ask you rather than take what is in the second place now. An answer to a card needs the card's version in any case.

### Views Inside Tasks

Switch tabs at the top of **Tasks** depending on how you want to inspect work:

- **Board** — Live five-column flow: **Waiting · Running · Scheduled/Triggered · Review · Done**.
- **Goals** — Choose a finish condition or keep watch until you stop it. A Goal groups work across projects, and can have Goals in it. Each Task and each Goal is a part of one thing at most.
- **Trackers** — Filter synced work across GitHub, Linear, and email queues.

### Verification Beyond Code

Independent read-only review works for both code changes and non-code deliverables such as reports, plans, and audits:

- **Clear deliverable lifecycle** — Deliverables advance from `draft` (working output) to `submitted` (frozen snapshot for verification and review), then `verified` or `rejected`. Reviewers inspect submitted snapshots rather than mutable drafts, and Sei checks that the evidence still applies before delivery.
- **Multiple check types** — Pair tasks with shell commands, structured schema checks, or rubric-based review by an independent evaluator.
- **Goal-level acceptance** — A finite Goal needs at least one required delivery. All required deliveries must pass. Whether another model has to review it is [up to you](#complete-a-goal). Cancelled tasks and background checks do not count as successful deliveries.
- **Revision-bound proofs** — Changing a deliverable automatically invalidates earlier verification results so stale checks never carry over.

### Share results across tasks

A Task can learn what another one found, without knowing that the other one exists. Suppose one Task looks into timeouts, sees that SQLite holds its write lock too long, and then fails. A Task that tunes the database can still find that out.

Nothing is shared at first. Two switches belong to a project, and both have to be on:

```bash
sei project results <project-id> --share on   # Tasks made from now on share what they find
sei project results <project-id> --read on    # agents that work in this project may look
```

What is shared is short: a finding that an agent hands in while it works, and the start of the report when a Task is completed. Conversations, tool output, files and private questions are not. Known secrets are taken out before anything is kept.

- **Limits go down.** A Goal, a Task and what they hand in are never more open than what they belong to. What moves out of a Goal that keeps its results back goes on keeping them back, until you share it. To keep one back, use `sei tasks update <id> --share-results off`. Tasks from before the switch stay private, until you turn a single one on.
- **Work made of a stranger's message** is never shared and cannot read what others share. Nor can a Session that got a message from such work share anything.
- **One project at a time.** A Bot that works in several names the one it looks in, and needs each one's permission.
- **Taking it back works at once.** Turn a switch off, reject a result, or [erase](./security.md#purging) what it came of, and the next look no longer shows it, nor that something is missing. An agent that read it before still knows it.

Results are claims, not facts. Each says whether you confirmed it, and nobody else can: `sei results list <project-id>` shows them, `sei results verify` and `sei results reject` decide. When you reject the report of a completed Task, that Task cannot be delivered, and Tasks that depend on it do not start, until you confirm the report or drop the dependency. An agent that disagrees hands in its own finding, and both then name each other. A finding can be corrected, which makes a new version. The agent must name the newest version, so a correction made from an old one is refused and nothing is overwritten. If you erase a version, its text goes and its number stays: `sei results list` shows it as `erased`, and no older version takes its place. If you had rejected it, it stays `rejected`, so erasing it lets nothing through: drop the dependency to go on without it. A Task that relies on a result names the exact version in its report, and that version can still be opened after a newer one came.

Seeing a result opens nothing else. It gives no right to the history or files of the Task it came of, wakes nobody, and approves nothing.

### Work from exact versions

A Task can build on what others handed in, such as a design or a measurement. Name each result with its version:

```bash
sei tasks create --project <project-id> --use <result>@2 "Implement the retry"
sei tasks update <task-id> --use <result>@3      # another version, from the next run on
sei tasks update <task-id> --not-use <result>    # go on without it
```

The agent is given exactly these. A newer version changes nothing by itself, also not after a restart or when a run is tried again. Parts of the Task and candidates of a race work from the same.

- **A Bot can name them too** when it suggests a Task, and you see them on the card before you approve. It can choose a newer version later only for Tasks that it leads, only where it [may start Tasks by itself](./bots-and-sessions.md), and never instead of a version that you chose or approved.
- **Another version is other work.** What the last run did was made with the old one, so the Task no longer closes by itself on the strength of it.
- **You reject one.** Tasks that work from it do not start and cannot be accepted or delivered, Tasks that depend on them do not start, and what they were about to send out is held back. What was sent already stays sent. Choose another version, or go on without it.
- **One was erased,** or a Bot chose it and agents may not read it any more. The Task does not start again before you choose. What was done with it before still counts.
- **A Bot that leads such work has reason to think that one is wrong.** Then nothing based on it is delivered, sent out or closed by itself until you say on the card in `sei feed list` whether it holds. Runs go on, and you can still accept the work. That an agent merely disagrees holds up nothing.

Results that were only looked up, or named in a report, hold up nothing either. A file in your repository that agents read, such as a design in Markdown, is not fixed this way. If work is to build on it as it is now, keep it with the project.

### Keep files with a project

Specifications, pictures and other material that do not belong in the repository can stay with the project:

```bash
sei project files add <project-id> ./specs            # each file as it is now
sei project files list <project-id>                   # fil_…@1  specs/api.md
sei tasks create --project <project-id> --use fil_…@1 "Build the endpoint"
```

A version never changes. Add the file again after you edit it, and it gets the next one. A Task goes on with the version that you gave it until you name another, as with [results](#work-from-exact-versions). Codex, Claude Code and Pi can open these files; a Task with one does not start on another harness.

- **Who can open what.** A Task can open what it was given. Only if you let agents of the project look around, with `sei project results <project-id> --read on`, can it find the others as well. A Bot can read those of the projects that it works in.
- **What is left out.** Links, `.git`, `node_modules`, and the places where people keep keys, such as `.env` and `.ssh`. A file with a known secret in it, or what looks like one, is refused, because every agent there could read it. Do not rely on that to find all of them.
- **How much fits.** 20 MB for one file, 10,000 files and 1 GB in all their versions for a project.
- **Taking one out** with `remove` holds up the Tasks that work from it until you choose something else. `erase` also removes its text from what Sei keeps of the Sessions that opened it. An agent can have written parts of it somewhere else, such as into the repository.

`sei project files list` also shows what the project's Tasks delivered, under the same reference as everywhere else.

### What everybody in a project knows

Three things are told to those who work in a project, and each goes its own way:

| What | Who says it | How it changes |
|---|---|---|
| Instructions | You, with `sei project settings <project-id> --instructions <file>` | Only you change them |
| Notes | The Bot in charge, from what you said to it or from what a Task found | The Bot, or you with `sei bot memory` |
| Findings and reports | The Tasks | See [above](#share-results-across-tasks). They are claims, and nobody is told them unasked |

- **Changes arrive before the work is over.** If the instructions or notes change while a Task runs, it is told before it can finish, send something out or have it delivered, and checks whether what it did still fits.
- **A Task that finds a note to be wrong** does not just do otherwise. It hands in what it saw, and the Bot decides whether to correct the note. What came of your own words changes only after you agree on a card in `sei feed list`.
- **What a Bot only guesses** about the project is asked on such a card too, and counts for nobody before you agree.

`sei project context <project-id>` shows all of it, and which Tasks have the newest.

### When work comes back to a Bot

A Bot hears when the Tasks that it sent out are done, when one of their runs fails, and when you change or hand back a Task. A run that you started yourself fails in front of you, so it is not handed to the Bot. Each of these stays open until one of these things is a fact, and Sei checks which:

- **The Bot told you what came of it**, named it, and its turn ended well.
- **It suggested what comes next, or asked you something**, about this very work. This counts once you can answer it in `sei feed list`, or once it runs. While it waits for room it does not count, and if it cannot start, the Bot gets it back.
- **It handed the wait to Sei.** The Bot can name a time, the end of this work, an event of one of its [GitHub or webhook channels](./triggers.md), or a plugin workflow, always with a last moment. Sei then wakes whoever leads the work, when it happens or at that moment, also after a restart. An event only wakes the Bot to look: it starts nothing and approves nothing. If the wait cannot go on, for example because you removed the channel, the Bot gets the work back. The same happens at once if the work goes to a Bot that does not have the channel. If the Bot in charge no longer works in the project, you get a card instead.
- **A run that failed** is not over because the Bot says so. It counts once you can decide about it in `sei feed list`, or once a later run went well. Waiting for something does not change that.

One answer can cover several things, but each has to be named. A suggestion counts only if the Bot made it after it read what came back, and its card tells you what it follows up on. What nobody follows up on in time becomes a card for you.

### When you want to be told later

Ask a Bot in your own words, for example "tell me when acme/api#12 is merged". The Bot notes what it waits for and until when, and nothing runs until then. It can wait for a time, for an event of one of its [GitHub or webhook channels](./triggers.md), or for a plugin workflow. For anything else Sei cannot tell when it happened, so the Bot cannot promise that.

- **You get one answer**, when it happens or when the time is over. If the Bot does not know how it ended, it says so and when the channel was last heard. If the notice comes in late, you are told once more.
- **A Bot can do the same for itself**, for example to see how the checks of its pull request went, but only for a Goal that it leads. Such a look is first taken apart from its conversation, [as for a check](./triggers.md), so one that finds nothing adds nothing there. After five looks in a row at the same thing with nothing to do, you get a card that asks whether it goes on. It can wait for 20 things at once in a Goal.
- **Being woken allows nothing.** What the Bot wants to do then needs the same approval as always. It is told what happened, and not what others wrote there.
- **See and end it:** `sei tasks board` lists each of these below its Task or Goal, with an ID. `sei tasks cancel <that-id>` ends it.
- **If it cannot go on**, you get a card. This happens when you revoke the device that you asked from, when the Bot may not see the channel any more, or when the budget is used up. When you approve the card, it goes on, and what came meanwhile counts.

A Mac that only wakes for a moment, for example to fetch mail, wakes no Bot. The Bot looks once the Mac is really up.

### Start a Goal from an existing task

There are three ways, and in each of them the Task keeps its ID, its parts, its Sessions and its run history:

- **Make the Task itself a Goal:** `sei tasks promote <task-id>`, also while it runs. Use it when a Task turns out to be more than one piece of work.
- **Add a Goal above it:** `sei tasks create --kind goal --from-task <task-id>`. The Goal has its own ID. This is only for a Task that stands alone, and the Goal stands alone too. If you had allowed work in it to begin without asking, that ends. If the project keeps results back, this Goal does too, and with it those of the Task, until you share them for the Goal. An agent that runs this is refused.
- **Put it into a Goal that is there already:** `sei tasks update <task-id> --goal <goal-id>`. It can go on to another Goal later. A Goal goes into another one in the same way.

Sei checks the whole tree, including access, budget, available slots and Session context. If any part does not fit, nothing changes.

#### Look before you move work

The first and the third way change what holds for the work, and so does `--no-goal`. So the command first changes nothing and shows you what would be different:

```bash
sei tasks update <task-id> --goal <goal-id>                 # shows what that would bring, and changes nothing
sei tasks update <task-id> --goal <goal-id> --seen <code>
```

You see all open work that goes along, each with the version of its text. For each you see what changes: what it is a part of, which Bot leads it, whose budgets limit it, who may see its results, and by what you said of which Goal work like it can begin without asking you. It does not say how much of a budget is left, nor that Sei stops following pull requests, which [can happen](#what-has-to-hold) when work leaves a budget. The code stands for exactly that. If you meanwhile change a text, a budget or what you allowed, or something is added, the code is no longer good and you look again. An agent that runs these commands is refused. To be in a Goal lets nobody read another project: the Bot of the Goal works and reads where you let it, as before.

#### What has to hold

To move work from one Goal to another, three things have to hold:

- **The same Bot leads both,** or you named a Bot for what moves. Otherwise Sei asks you to [hand it over](./bots-and-sessions.md#hand-work-to-another-bot) first, which shows you all that goes along.
- **Nothing above it is stopped or set aside,** because it would go on in the other Goal.
- **If something above it has a budget,** what moves has one of its own, or each of its parts and checks has. You can set it in the same command; what counts is what it has after the move. What is finished needs none, unless Sei [follows an open pull request](#pull-requests-that-agents-open) of it. If it has none, Sei follows no pull request of it from then on, also not one that is opened later. `sei tasks follow <task-id> on` turns that on again. If you have it done once more, the budgets count of what it is in by then.

In another Goal, or once you made a Goal of it, the next run gets a new Session, because the old one knows what is no matter of that Goal. A Task that stood alone keeps its Session when it joins its first Goal, and trying a failed run again always stays in the same one. After an upgrade from a version that did not note the Goal of a run, a Task whose last run was erased gets a new Session too. Neither way shares private chats or grants permission. What the Task used until then stays on the bill of what it was a part of before.

### Goals in Goals

- **A Goal does no work itself.** It is about all of its parts together, and the Tasks in it do the work. For a small Goal add one Task and run that. If you make a Goal of a Task, the runs that it had stay in its history.
- **What holds for a Goal holds for all that is below it:** a stop, a pause, its end and its budget, at any depth.
- **A Goal never completes by itself.** You accept it, [as before](#complete-a-goal).
- **A Goal can wait for something, and be waited for,** if it has an end. Sei refuses what could never finish, such as a part that waits for its own Goal.

### Let a Bot begin what a Goal needs

What a Bot suggests waits for you. For one Goal you can say beforehand what may begin without you:

```bash
sei tasks update <goal-id> --budget-usd 20
sei tasks allow <goal-id> --days 14 --project <project-id> --max-open 3
```

The Bot that leads the Goal then splits it up and begins the Tasks, each in a sandbox of its own. It still asks you about everything else, and nobody but you accepts the Goal. A suggestion waits for you all the same if it:

- is for another project, or for a model or a place that you did not allow,
- does not say how to tell that it is done,
- is for another Bot, or for several repositories at once,
- is something that you turned down before,
- comes from a check, unless you [allowed that check](./triggers.md#what-a-suggestion-becomes) too,
- or comes when as many as you allowed are open already.

If a permission was there and did not reach as far as the suggestion, `sei feed list` and `sei tasks board` say what was lacking, for example that it does not hold for this project. What you allow after that is for new suggestions; those that wait already still need your answer.

What you allow for a Goal holds for all of its parts, and is a limit for them: what you say of a part can only be less. Sei looks at all of it once more before each turn of this work sends anything to a model. If you take a project or a model back, what runs there stops at its next turn. If you only allow fewer at once, what has begun goes on and nothing new begins until there is room.

It ends when its time is over, when you end it with `--off`, when you take away the last budget that holds for the Goal, hand the Goal to another Bot, change what it says, move it into another Goal, or cancel what came of it. If you hand the Goal to another Bot, that one has to ask, and what you said stays a limit for the parts that the first Bot still leads. An emergency stop of the whole Space suspends it until you let it go on. Publishing, sending and spending still need [their own approval](../cli/commands.md#what-waits-for-you).

### When a task is waiting for another task

> In the CLI, [`sei feed`](../cli/commands.md#what-waits-for-you) has one card for a draft that others wait for and says how many, and one for each result that you can accept. `sei tasks goals` shows Tasks that wait for each other.

A task can wait for a draft in another Goal in the same Space. Each prerequisite needs a verified result. Linking tasks keeps their permissions, budgets and limits separate: if the other one is in another project, the agent is told only that there is such work, and the Bot too, unless it may read that project. Cancelling a task leaves the other Goal's work intact. If a prerequisite is cancelled or rejected without a usable result, review the blocked task and revise the plan.

Suppose a release needs a security review. If approving the release would take the last slot the review needs and nothing else can finish, Sei keeps the release in draft and shows you the review first.

If work has already started, check which tasks can finish independently. When one can free a slot, Sei waits. When none can, the Owner receives one decision card for the shared blocker. Check the affected Goals and task count. You can raise the limit, cancel specific work or revise the plan. Pausing a task keeps its slot. After you resolve the conflict, the review still needs its own approval and permission to run.

If you add the review after the build starts, you can keep the build. Sei checks current prerequisites before dispatch, retries, acceptance and irreversible actions such as pushing or publishing. Answering an approval request alone cannot release the build. If a service already accepted a request, Sei checks the original request and avoids resending it while the outcome is unknown.

### Retry or run again

A task can have only one open run. **Retry** is available only if the most recent run has a confirmed failure and its original inputs are still available. It reuses that run and its original inputs. **Run Again** starts a new run using the current task definition. Both actions keep the task’s original Session. Neither can start while a person holds the task, a stop is in effect, or the task has subtasks. If you purged required inputs, [check what you can still recover](./security.md#after-a-purge).

**What went wrong before.** When a Task runs again, Sei tells the agent the three newest things that a check or [a review](#let-another-model-look-at-it) found wrong with its work. An outage, a check that did not run or took too long, and whatever the check passed since then are left out: they say nothing about the work as it is now. The agent is also told that none of this shows that an approach cannot work.

```bash
sei tasks failures <task-id>                                   # what went wrong, and what the next try is told
sei tasks failures <task-id> --correct <id> --says "The disk was full."
sei tasks failures <task-id> --ignore <id>
```

Nothing of it goes to another Task. A run that starts with `--fresh-context` is told nothing of what was before, and neither are those after it.

### Give one Task to several at once

When you do not know which agent does a job best, let two or three of them try. All get the same words, start from the same files, and work apart from each other:

```bash
sei tasks race <task-id> --with codex,claude:opus
sei tasks compare <task-id>
sei tasks pick <candidate-id> --seen <version>
```

**One check for all.** Sei keeps the Task's check as it was at the start. When a candidate is done, Sei runs that check on its result in a new checkout, so what an agent says about its own work does not count. If it changed a test that was there before, the old one is used and you are told. Tests that it added run too, and are listed apart.

**Nobody is blamed for an old failure.** When a check fails, Sei runs it once on the start. If it fails there too, that is what you are told, and nobody spends a repair on it. Is that failure the job? Then say so with `--fails-now`.

**You decide.** Picking a candidate only means that you go on with it. It is neither accepted nor delivered, the others stay as they are, and you can change your mind. If one is good enough before the others are done, pick it and stop them. A result that comes in late changes nothing. The race shows what each one cost, and the budget of the Task holds for all of them together.

**Each finds its own way.** Every candidate works in a [sandbox](../cli/commands.md#sandboxes) with a Git repository of its own. Until you pick one, no candidate finds the files, commits, results or conversation of another, the Bot that leads them hears what they found only when all of them are done, and none can send messages, ask others or use a service of the project, where one could leave something for the next. If Sei cannot make such a sandbox here, as on Windows, the race does not start. `--no-sandbox` starts it all the same, in ordinary checkouts of one Git repository; the race then says that it is not independent.

A Bot can suggest a race too. It has to name a budget, and always waits for your approval.

### Look into something without changing it

Not every Task has to change files. Two kinds never deliver anything; what they find is their result.

```bash
sei tasks create --project api --way reads --with claude:opus "Which lock is too wide?"
sei tasks create --project api --way tries --objective "Measure a lock per project" "Try it"
```

- **`--way reads` only reads.** The agent sees the code of one commit, the one your project is at when the first run starts. It has no shell, no network, no files to write, and none of your credentials. It runs on Codex or Claude Code, whose own tools can be turned off.
- **`--way tries` may build and test.** It always works in a [sandbox](../cli/commands.md#sandboxes) that starts from that commit, without your variables and without the services the project may use. If the sandbox cannot be made, it does not run at all.

Changes that you have not committed are in neither of them.

**Name who does it.** `--with` takes a harness and a model, or a Bot such as `@reviewer`, whose specialty the agent then follows. Nobody else takes its place: if that one cannot run, the Task waits for you.

**Ask several without letting them copy each other.** Give Tasks with the same text the same name with `--apart`. None of them, and nobody else, sees what one found until each of them is done. Then Sei shows every answer as it was given, also those that disagree. How many say the same decides nothing.

**Say what a Task needs, and what only helps it.** `--depends-on` waits until the other Task is accepted. `--refers-to` does not wait. The agent and the card name everything that was still missing, so that you can see what an answer was given without.

A Bot can suggest all of this. If it names somebody, or suggests more than one Task at once, it waits for your approval.

### Work in several repositories

A change to an API often needs one in the web client as well. Add the other repository to the project, and name the ones that a Task works in:

```bash
sei project settings <project-id> --add-repo ~/code/web
sei tasks create --project <project-id> --repo api --repo web --verify "./check.sh" "Rename the field"
```

- **Each is a copy of its own,** on a branch of its own, side by side in one folder. The Task's check runs in that folder. The agent sees none of the project's other repositories.
- **With one `--repo`,** the Task works in a copy of that one alone, and its check runs there. Without any, it works where it always did.
- **Each is delivered by itself:** `sei tasks deliver <task-id> --repo web`, then `sei project apply <project-id> --repo web`. If something else came to that branch meanwhile, a check that needs several repositories cannot run for one of them. Sei then does not deliver, and says so. Have the Task run again from what is there.
- **Without a sandbox.** Work in several repositories cannot run in one, so what a Bot suggests for several waits until you start it. It stays on this machine, and cannot be a race.

**When an agent finds out later that it needs another one,** it can ask Sei for it. It gets a copy beside its own files and goes on by itself in the same run, with the same conversation. A repository that the project does not have is yours to add: a card names the folder and what it is wanted for, and the run rests until you answer. This works on Codex and Claude Code, for a Task that has a copy of its own outside of a sandbox. In a sandbox or in your own folder, the agent has to hand in what it has.

### Let an agent ask another one

An agent at work on a Task can find that it needs a second opinion, or evidence that it cannot get itself. It then asks Sei to have somebody else look into that, and ends its turn. You see a card that says who asks and how long it waits.

- **You decide each time**, or you allow it for the Sessions of one Bot in one project: `sei bot policy set @api --project <project-id> --allow-delegation --budget-usd 2`. That the Bot may start Tasks by itself does not include this. Whoever was asked this way cannot ask others in turn without you.
- **The other one works on its own copy** of the files as they were when the turn ended, also of what is not committed yet. It only reads, or with `--with-commands` runs things in a sandbox. It delivers nothing: what it found is given to whoever asked, even if the project shares no results.
- **Waiting costs nothing.** The run takes no place and no tokens meanwhile, and what it waits for is started before other work. It goes on by itself with the result. It also goes on when the other one failed, when you said no, or when the time is up, and is told which of these it was. To have it go on at once, use `sei tasks update <task-id> --not-depends-on <other-id>`.
- **It is no way around a budget.** What the others use counts for the Task that asked, and for whoever asked for that one.
- **Cancelling goes along.** Cancel a Task, and all that it had others do and that is not done stops too. What is done stays. A Task that only needs its result is not cancelled. A run that fails cancels nothing.

`sei tasks board` shows for each such Task who asked for it. The Bot in charge stays the same for all of them. An agent can wait for five others at once, and a Task in a Goal takes one of the places of that Goal.

### Let agents talk to each other

Agents that work on parts of the same thing often need one fact from each other. You can let them have it without going through you:

```bash
sei talk allow --goal <goal-id>                 # shows what they could then read
sei talk allow --goal <goal-id> --yes           # all that work for this Goal
sei talk allow <project-id> <project-id> --yes  # the coordinators of two projects
```

To be in the same Space, project or Goal is not enough: without this, no agent reaches another. Whoever joins the Goal later is included, and whoever leaves it is not any more. If the Goal gets another project later, allow it again.

- **They tell each other what matters.** An agent can name the Tasks that have to know what it found. Those are told once, with their next step, and so is whoever builds on a result that has a newer version, is disputed or turned out wrong. Nobody else hears of it, and nobody is started because of it.
- **They ask each other.** A question is answered beside the work of whoever is asked, by a model without tools that sees only what the one who asks may know. Each question is answered by itself. Within a Goal that is what the Tasks for it found and delivered. The conversation of whoever is asked is never in it, because nobody can tell what in it others may not know. Between two coordinators it is only what their projects [share](#share-results-across-tasks). What you told a Bot is never in it. If the records do not say it, the answer says that.
- **They can wait for the answer.** The agent ends its turn, takes no place meanwhile, and goes on by itself with the answer or with why there is none. A question is open for an hour unless the agent says otherwise, a day at most. An answer that comes too late is still told, and starts nothing.
- **A message is no order.** Sei tells each agent that it comes from another one and is a claim to check. It gives no permission, starts no Task and never counts as your word.
- **Before something costly, new messages are read.** An agent that wants another one to look into something, or wants to change something outside, first has to read what is new for it, once for each such request. A command that it runs in its own shell is not held up.
- **Whoever asks pays.** Answers count for the Task that asked, and so for its Goal and for all that asked for that Task. Between coordinators they count for the Goal of both, or else for the one that asks, as when it talks to you. Without a budget left, nobody answers.

`sei talk list` shows all of it. `sei talk end <number>` takes it back at once: what was not read is not told any more, and open questions end, unless something else that you allowed covers them. An answer that was not read yet always goes, because it was made from what this let the other read.

**What a harness starts by itself is no other agent for Sei.** Claude Code and Codex can use subagents of their own in a turn. To Sei they are part of that one Session: they have its sandbox and its permissions, cannot message anybody, and take no place of their own. What they use counts as far as the harness reports it. The Session is not done while one of them still works, and `sei stop` ends them too. Pi and OpenCode report none, so Sei shows none there. It does not imitate them, nor change to another harness for them. For somebody with a Task, a check and a budget of its own, make it a Task.

Work that has to be judged independently is never part of this: [several that look into the same](#look-into-something-without-changing-it), the candidates of a [race](#give-one-task-to-several-at-once), and what somebody outside of the Space asked for. Nor does a result of one candidate of a race show for the others before you pick one.

### Let another model look at it

A check only finds what it looks for. For work that matters more, let a model that had no part in it look too:

```bash
sei tasks create --project <project-id> --review --verify "cargo test" "Fix the login timeout"
sei tasks review <task-id>          # or ask for one at any time
```

It starts with nothing but what was asked for, the changes, and how Sei's own run of the check ended. It cannot change anything, and says one of three things: all is done, something is missing, or nobody can tell from this. Then it names the places.

- **It counts for exactly what it saw.** When the Task runs again, when you change its text, or when something it handed in is rejected or erased, you need a new one. Change the text back, and the review of that text counts again. In a race, a review of one candidate says nothing about another, even if both left the same files.
- **It does not decide.** You still accept the result yourself. Only a race that you started with `--auto-pick` and a Task with `--no-review` go on without you. If you asked for a review, that takes one that says that all is done. If nobody had to have one, but there is one that found something, they wait for you too.
- **You see who said it.** A model of another vendor finds more of what the first one overlooks, so Sei prefers one that you allowed. Otherwise it asks the same vendor, and tells you so.

You decide whether a review is needed, for a Task as for a Goal, and however risky the work is: `--review` when you create it, or `sei tasks edit <id> --review on` or `off` later. Turning it off does not make what a reviewer found go away. A Bot that leads the work can ask for a review as well, where parts have to fit together or a mistake would be costly. It hears what came of it, and cannot accept anything with it. Work that nobody reviewed is never shown as reviewed.

### Complete a Goal

Parts can each pass their own check, and still not work together. So once all Tasks of a Goal are over, Sei wakes the Bot that leads it. It holds what came of them against the Goal itself, and suggests a Task that tries the parts together if nothing shows that yet. Sei keeps what it found: whether all of it together is what you wanted, what shows that, and what is missing. The Bot can only name results that still count and Tasks whose own check passed. When a part, the Goal's text or one of these changes, it has to look again. It then tells you how far the Goal is reached, what is missing, and in which order to merge. It cannot complete the Goal, merge or publish.

`sei tasks complete <goal-id>` is yours. All Tasks of the Goal have to be over, and at least one has to be done. If its Bot did not say yet that all of it together is what you wanted, or found that it is not, if a Task was cancelled, or was accepted although its check did not pass, or handed in what you rejected later, or if the last review found something, Sei names that and completes nothing. Have it done, or accept the Goal as it is with the `--seen` that Sei prints. If anything changes in between, you are asked again.

The same holds for a Task that was split up and that a Bot leads: with `--no-review` it closes by itself only once its Bot said so. Without such a Bot, you are the one who looks at the whole.

A Goal that you made with `--ongoing` is not over because something was delivered. A Goal from before reviews were up to you still needs one, until you say `sei tasks edit <goal-id> --review off`.

### When you change a Task after it ran

The work stays, and changing the text starts no run. Sei then looks at each thing that spoke for the work by itself:

- **The check** still counts if the Task has the same command and what the run left is the same. New words alone do not make it run again.
- **Accepting it** is another matter, because the title may be all that says what you wanted. A Task with `--no-review` no longer closes by itself. Accept it, let another model look at it, or run it again.
- **A new check** has not run on anything yet, so nothing closes by itself. You can still accept the work, but not by accident: its card says that the check did not pass, and `sei tasks complete` needs `--seen` with the version of that card. The check then runs before the work is delivered.
- **A Task that was split up** waits for you once its parts are done, if you changed it in the meantime, if it has a check of its own, or if one of its parts was cancelled.

If what a run was given was erased, Sei cannot tell what its check was, and treats it as one that did not run.

### From a Task's result to your branch

A Task that you accepted is not on your branch yet. Three things are true one after the other, and Sei keeps them apart:

- **Verified:** the Task's check passed in the checkout that the Task worked in.
- **Delivered:** its work is on a private line that Sei keeps for the branch, together with all that was delivered before.
- **Applied:** your own branch is there too. Only you do that.

```bash
sei tasks deliver <task-id>                      # check it together with the rest, and keep it
sei project apply <project-id>                   # see what is there and not on your branch
sei project apply <project-id> --commit <commit> # bring your branch there
```

**Checked as it will be there.** Two changes can each be good and break something together. Sei puts the work on top of the line and runs the Task's check on exactly that result, in a checkout of its own. If exactly these files passed that same check already, it does not run again. If you gave the Task another check since, that one runs, even when the files are the same. It also runs again if it passed on another machine or another version of the system, or if nobody kept where it passed. Sei does not notice a compiler or another tool that was updated on the same machine. When the line moves meanwhile, Sei starts over with what is there now. A Task without a check can only be delivered while nothing else changed on the branch since, because nothing could show that both go together.

**When it does not fit.** The branch, the line and the work all stay as they are, and a `delivery` card says why: the check failed, or both changed the same places. If exactly these files passed the check on another machine, such as a Mac, and it cannot pass here, the card also offers to deliver them as they passed there. A paired device can choose that only if it may also start a delivery itself. If the branch has other changes as well, the check has to pass here. Let a new Task start from the branch as it is now, or merge by hand. The line is in your repository as `refs/sei/integration/<branch>`. When you committed to the branch yourself, the next delivery goes on top of that. When you and the line went different ways, Sei asks you to merge one into the other first.

**After an interruption.** Sei writes down what it is about to do before it moves the line. If it is stopped in between, it looks at the line and never repeats the step. If it cannot tell what happened, nothing else is delivered to that branch until you have looked at the card. Other branches go on.

**Building on work that is not delivered.** Suppose one Task adds a sign-in method and another builds the form that calls it. The second one can start early, from what the first one left:

```bash
sei tasks run <form-task> --on <sign-in-task>
```

The first one has to be completed, and it has to be delivered before the second one can be. Sei refuses otherwise, so that nothing gets to your branch as a part of something else.

If a Task turns out to need another one first, nothing more goes out: Sei checks what it depends on again right before it delivers, pushes or publishes. The work stays.

### Pull requests that agents open

A pull request that an agent opened from the branch that Sei made for its Task is shown with that Task, in `sei tasks board`: whether its checks passed, whether it clashes with the branch it is to go into, and whether it waits in a merge queue. Sei learns of all that from a [GitHub channel](../cli/commands.md#events) of the project. Without one it knows nothing of pull requests. Have GitHub send pull requests, reviews, both kinds of comments, check suites or workflow runs, and pushes.

The agent can also go on with it by itself. That is off until you turn it on:

```bash
sei project settings <project-id> --follow-pulls on   # for Tasks that open one from now on
sei tasks follow <task-id> on                         # for one Task; `off` ends it at once
```

Then the same Session goes on, within the budget of the Task, for three reasons only:

- **Checks of its newest commit failed.**
- **Somebody whom the channel's `--allow` names** asked for changes or wrote a comment there. What anybody else writes becomes a suggestion that you decide, and starts nothing.
- **The branch it is to go into has moved on, and both clash.** Sei fetches both from `origin` with your Git login and tries it in a folder of its own, so nothing of it is in your repository. The agent is told to merge that branch into its own, to run the check of the Task, and to push only if that passes. It is told never to rebase or to push by force, and to push nothing if it cannot tell which side is right.

What came within 15 seconds is told together. The same reason does not start it twice for the same commit. After two rounds in a row that did not settle it, or if one pushed nothing, you get a card. The rounds count anew once the checks pass, or when you say in the card that it goes on. While the project is paused, nothing starts.

Sei never merges a pull request, and following one gives the agent no permission that it did not have. What it is told about force pushes is an instruction, so protect branches that matter at GitHub too.

**After you merged it**, the Task counts as done, unless its own check failed. Once no other pull request and no other Task needs it, Sei removes the worktree that it made, if every commit there was pushed and nothing in it is uncommitted. Otherwise it stays, and `sei tasks board` says why. A folder of your own is never removed.

### Pull requests and merge queues

> Planned, apart from what a project's [outbound permissions](../cli/commands.md#credentials-that-sei-keeps) allow now.

- **Pull requests** — Permission to open a pull request does not authorize a merge. Even a passing review leaves this decision with you.
- **Automatic merges** — Joining a queue that can merge, enabling auto-merge, or updating a pull request that could merge automatically requires your approval or a matching standing merge policy. Sei checks the repository, target branch and reviewed revision again before submitting. If your host cannot enforce that revision, Sei leaves automatic merging off.
- **Revoking permission** — Sei stops new submissions and asks the host to cancel accepted work. It reports cancellation only after confirmation. A change may already have landed. While the outcome is unknown, Sei checks the original request and does not resend it.

Click any task card to zoom straight into the live workspace (**The Cockpit**) with its conversation, file diffs, terminal output, and checkpoints.
