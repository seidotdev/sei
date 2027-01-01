# Bots & Delegated Sessions

> You can already talk to `@sei`, to project coordinators and to specialist Bots [from the command line](../cli/commands.md#bots). [`sei tasks lead`](#hand-work-to-another-bot) hands a Task or Goal to another Bot. What a Bot [keeps between conversations](../cli/commands.md#what-a-bot-keeps) you can read, correct and take back at any time.

Sei is **Bot-only** at the conversation layer: you always talk to a named **Bot** with clear responsibilities, while every investigation, code edit, or deliverable runs inside an isolated **delegated Session** managed by that Bot.

## Bots (Your Entry Point)

A **Bot** is a long-lived agent in your Space with its own identity, instructions, memory, and schedule:

- **Built-in Space Coordinator (`@sei`)** — Every Space starts with one built-in Space Coordinator named **Sei** (`@sei`). Its name is fixed and it cannot be deleted or archived; when idle it uses zero background processes or quota, and you can pause proactive wakes or reset its context anytime. Moving a Space carries its coordinator identity and history to the new host, recovering a Space restores it in its snapshot state once Space recovery checks pass, and cloning a Space creates a fresh Space with its own **Sei** coordinator while keeping the source history read-only. The Space Coordinator plans across projects using structured summaries and progress without direct access to source files.
- **Built-in 1-to-1 Project Coordinator** — Every Project automatically gets one dedicated Project Coordinator when you add or import the project (idle with zero running processes until needed, renamable, and kept inside **Projects** in the sidebar so your top **Bots** list never fills up with dozens of project coordinators). A Project Coordinator cannot be deleted on its own while its project is active, and archives automatically when you archive or remove the project. Neither coordinator writes code directly, and two Project Coordinators never free-chat or dispatch directly to each other: cross-project work is organized on the work graph through **`@sei`** (or a specialist Bot authorized for all involved projects), and once a task dependency exists, Sei delivers permission-filtered readiness and constraint updates directly to the downstream Project Coordinator.
- **Specialist Bots (`0..N` Authorized Projects)** — Create as many specialist Bots as you need (for example, a **Code Reviewer Bot**, **QA Bot**, or a shared **Release Bot**). Creating a Bot from a project pre-selects that project, and you can grant a specialist Bot zero, one, or several explicit projects — multiple specialist Bots can serve the same project without needing a separate project-only Bot type.

- **Private chat, multi-project scope, and specialty focus** — Each specialist Bot serves only the explicit projects you authorize (new projects are never added automatically) and keeps a single continuous Owner-private main conversation and shared domain memory (concurrent deliverables run as separate per-project Tasks and delegated Sessions rather than extra Bot side chats). Each specialist Bot enforces its defined specialty through its system instructions: it answers only questions within its role and runs or dispatches only operations within its role, declining unrelated requests and pointing you to **`@sei`** or the appropriate Bot (delegated Sessions executing an approved Task receive the task brief without that bot-level refusal rule, while patrol proposal Sessions filter out non-specialty noise). With zero projects assigned, a specialist Bot answers specialty questions only and cannot start project tasks; unbinding or archiving a project revokes standing approvals for that project immediately without deleting the specialist Bot. Only the Space owner can read a Bot’s main conversation, and your messages take priority over background checks.
- **External threads** — Incoming threads stay separate. They can propose work but cannot read your private chat or change a Bot’s memory. Review requests and replies in the Sei app before anything is sent. Untrusted senders and pull requests from external forks cannot run code on your machines. Your Git hosting service handles those checks.
- **Explicit Bot Creation & Lead Handover** — Bots are always created explicitly as new persistent agents rather than promoted from a Session. You can hand over an active Task or Goal from one authorized Bot (such as a Project Coordinator) to another (such as a specialist Release Bot) while keeping existing delegated Session IDs, history, and permissions intact.
- **Fair Execution Across Bots** — Each Bot has an active-Session cap with round-robin scheduling so one busy Bot fanning out sub-tasks cannot starve your foreground turns or other Bots in your Space.
- **Scoped Pause & Cancel** — Pausing, cancelling, or archiving a Goal or Task follows the work graph (`Goal → Tasks → delegated Sessions`) and never interrupts a Bot's unrelated work.

## Delegated Sessions & Lightweight Modes

Every **Session** is the one of an agent, and keeps the place in the history of the Bot or agent that made it. Another Bot in charge, another harness or a reset does not move it. It runs focused work inside a Workspace:

- Investigating a bug or answering a repository-level question (short-lived read-only investigation Session that releases its process as soon as it reports back)
- Implementing a feature, fixing a bug, or preparing a verified report (formal leaf Task bound to one logical Session across runs and retries)

You can click any running or sleeping delegated Session to inspect its timeline, expand nested subagent steps on demand, view file diffs and terminals, send guidance, or explicitly **Takeover** the task. When a Project Coordinator or authorized specialist Bot inspects a delegated Session's history (across active or archived sessions), Sei returns a compact **event skeleton** by default — messages, reports, and one-line tool action summaries with status and exit codes — and lets the Bot fetch bounded `tail` or keyword slices of a specific event only when needed for debugging, keeping long command outputs from flooding the coordinator's context. When a Session finishes, its history and checkpoints remain searchable while its background process and any idle auxiliary workspace terminals unload automatically without resurrection noise.

### Archived history

30 days after the last run of a Task, Sei moves the history of its Session out of the database into a compressed file in the Space directory. Another number of days goes into `config.toml` there, for example `archive_after_days = 90`. Nothing is lost, and nothing is moved while something is still open: a running or resting run, a waiting input or approval, a Task somebody took over, a fork that shares the history, or an action whose result is unknown. Sessions you started yourself, for example with `sei exec`, are never archived.

- **Reading works as before.** `sei logs`, `sei diary read` and `sei session fork` use the file when they need it. Search finds an archived stretch by the Session's title and its last report, not by every word.
- **An archived Session takes no prompt.** It cannot be switched or rewound, and its last run cannot be retried. Sei says so and sends nothing.
- **`sei tasks run` opens it again.** The run gets a new native session, which is told the last report and that earlier history can be looked up, not the old text itself.
- **A damaged or missing file is reported, never skipped.** Include the whole Space directory in backups, not just the database.

### Lightweight & Incognito Modes

- **Side question (`--btw`)** — Ask about any Bot or delegated Session, also one that is finished or archived, without adding anything to its history and without starting it again: `sei session send <session> --btw "Why did you drop the cache?"`. The answer comes from the history that Sei kept, and says so when something is not recorded.
- **Private question (`--ephemeral`)** — Ask a Bot something that does not become a part of its conversation: `sei bot send <bot> --ephemeral "…"`.
- **Unassigned Questions & Scratch Work** — Message **`@sei`** directly when your question is not tied to a project; if **`@sei`** needs a temporary directory for a throwaway script or draft, it dispatches a short-lived delegated Session in the Space's built-in Scratch workspace automatically.
- **Headless One-Shot (`sei exec`)** — Run non-interactive checks or bounded verification-and-repair jobs from scripts and CI under the target project's Project Coordinator (or **`@sei`** outside a project).

For side and private questions, the model has no tools and can change nothing. Sei keeps neither the question nor the answer, only how much the model was used. To keep a conclusion, write it into a Task yourself, with `sei tasks create`. The company that runs the model gets what you ask, under its own terms; Sei tells its tool not to save the conversation on your machine.

### Steering a Running Delegated Session

- **Steer** adds guidance to the running turn. It never stops a running command, and the agent usually reads it once that command returns. Codex can take guidance during a turn; for other harnesses it opens the next turn, and Sei tells you so. Sei shows separately whether the guidance waits, was handed over, or is in the turn's input, so "sent" is never shown as "read".
- **Interrupt** stops the current turn or tool call. You must choose it explicitly.
- While an agent waits for your answer to a question or approval, new messages and child results queue up and arrive after you answer, so they never break the prompt.
- **Safe Delivery Across Task Switches & Resets** — Queued messages remember the task they were sent for. If the Session switches tasks, resets context, or rewinds before delivery, pending items pause so you can confirm or discard them instead of silently hitting the wrong task; late updates for an inactive task stay in that task's record without interrupting unrelated work.

### Graduated Autonomy (Bound to Bot, Scope, and Model)

Bot-initiated work, ambiguous or multi-task requests, and eyes-free voice commands start in propose-first mode: they create draft tasks for your approval before acting. A clear single task you submit directly to **`@sei`** or a project Bot on screen dispatches right away with a summary that names the target project and what it runs on, and how to cancel it (external writes, pushes, and merges still require explicit approval). Over time, you can grant standing approval for specific scopes without handing over blanket autonomy:

- **One thing at a time** — Starting single Tasks and trying [paused work of a plugin](../cli/commands.md#work-that-a-plugin-carries-on) again are two separate approvals, and so is letting its Sessions [ask others](./feed-and-tasks.md#let-an-agent-ask-another-one). None includes another.
- **Bound to Bot, project, scope, and model** — Every standing approval applies only to the specific Bot, single authorized project, action scope, and models you approved, and to where each of them [sends your code](../cli/commands.md#where-work-that-starts-by-itself-may-go), so approving a shared specialist Bot on one project never grants automatic actions on another project.
- **No silent trust transfer across models** — Switching a Bot to a model that you did not approve automatically returns that scope to propose-first approval until you explicitly re-approve it. You can approve several with `--on`, and take one back with `--not-on`.
- **Instant fallback** — If you cancel a Task that the Bot suggested after its work was done, the standing approval to start Tasks in that project ends at once, and so does that of the [Goal check](./triggers.md#keep-watch-over-a-goal) it came from. `sei bot status` says why. Cancelling a Task before there is a result changes nothing.
- **Ends with the device that gave it** — When you revoke a device with `sei device revoke`, every standing approval that was given from it ends too. `sei bot status` says so.
- **Suspended by an emergency stop** — An [emergency stop](../cli/commands.md#emergency-stop) for the whole Space suspends every standing approval. When you release the stop, you choose which approvals to restore.

### When a Bot Wakes Up

Storing an event and waking a Bot are separate choices. For each source a Bot listens to, you decide which events to keep as context and when they wake the Bot:

- **Immediate** — Wake on every matching event.
- **Windowed** — Collect events and wake once per time window.
- **Record only** — Keep the event as searchable context without waking the Bot.

Each wake includes short summaries of the top new items, not just an unread count. Before starting a turn, Sei re-checks the trigger condition against current state: if the item was already handled, superseded by the agent's own push, or archived/deleted, the stale wake is discarded without spending tokens. Watchers also treat merge-queue removal, superseded check runs, and target deletion as terminal states so a Bot never waits forever, and changes to a Bot's configured provider or model apply on its next admitted turn. A Bot never handles the same event twice, even when two subscriptions deliver it, and your own actions (such as approving the Bot's pull request) do not wake it again. If a watcher keeps failing, it pauses and posts a Feed card instead of waking the Bot in a loop.

### One Bot for Several Projects

A specialist that works in several projects is one Bot, and you talk to it in one place. What it knows of one project does not get into its turns about another:

- **Each turn is about something.** That is the project that you name in your message, or else what you last talked about. To say it yourself, use `sei bot send <bot> --project <project>` or `--no-project`. Before it answers, `sei bot send` says which one it is.
- **It has only what belongs there:** what was said and found in turns about the same, its Tasks and notes there, and what it knows without a project. If you mean something from another project, name that one.
- **A Goal across projects.** If the Bot leads the Goal and works in all of its projects, `--goal <goal-id>` lets it read all of them together, for example to compare two versions before a release. You see what it makes of that. Whoever works in one of the projects does not: to suggest a Task there, the Bot first goes on in that project alone, without what it read elsewhere.
- **What it learns stays in the project.** If the Bot thinks that a note is good for all of its projects, a card shows you the exact text, and it counts only after you agree.
- **When you take a project away** with `sei bot set <bot> --unbind <project-id>`, a turn about it stops. The project is not read any more. A message about it that still waited is paused, and so is what comes after it: take it back with `sei session queue recall <queue-id>`, or give the project back, and then let the rest go on with `sei session queue resume <bot-id>`.

What a specialist did before Sei kept this apart, it does not remember by itself in later turns. It is still in its history, which you can read. Project coordinators and `@sei` work as before.

### When a Bot Is Stuck

If two turns of a Bot in a row fail and end its conversation, for no reason that waiting or signing in helps with, a card asks whether to [start it over](../cli/commands.md#bots). You can allow that beforehand for one Bot with `sei bot policy restart <bot>`:

- **Only what Sei saw itself counts.** What a model says about a Bot, or what is written in a conversation, never starts one over.
- **What is lost.** Its model no longer has the conversation. A condition that you only mentioned there has to be said again. Its history, notes, Tasks and what it still owes you stay, and your messages wait until you let them go.
- **Once.** If the Bot fails again before a turn of it ends well, a card asks you instead. The permission ends as the others do, and it does nothing while the Bot is paused, a turn of it is open, or nobody knows how something ended that it sent.
- **You are told.** Sei says in your conversation with `@sei` what it did and why, what waits, and later that the Bot works again. Until then it says that it has not been seen to work.

`@sei` can tell you how this machine, its coding agents and your Bots are, and what this version says about its commands. When you ask it what went wrong with a Bot or a Session, a model without tools reads that history, and only you get the answer, as a card. `@sei` itself never sees it, because text in there may be made to mislead it. It can suggest a new Bot, another harness or model for one, or a pause. Nothing of that happens before you agree.

If `@sei` itself does not answer, nothing depends on it: `sei doctor` checks the machine, `sei feed` has the card about it, and `sei bot reset @sei --reason "<text>"` starts it over.

### Hand Work to Another Bot

A Task or a Goal is led by one Bot: at first the project's coordinator, or the Bot that suggested it. Have another one lead it, also while it runs:

```bash
sei tasks lead <task-id> @release                  # shows what would go over, and changes nothing
sei tasks lead <task-id> @release --seen <code>
```

- **What goes over:** the Task or the Goal, its checks, and every open part that nobody was named for. Such a part always has the Bot of what it is a part of. Where you named a Bot for a part, that part and all below it stay with that Bot, also if it is the same one as above. The new Bot is told at once, also of what came back to the Bot before and is not dealt with yet.
- **A part can have a Bot of its own:** name one with the same command and the ID of the part. A Bot cannot do that, only you.
- **Take such a part along:** add `--also <part-id>`, once for each, both times. From then on it follows what it is a part of again.
- **What is done stays** with the Bot that led it. If you have it done again, it follows what it is a part of, or stays with that Bot if the other one does not work in its project.
- **When something changed meanwhile**, the code does not hold any more and nothing is changed: other parts, another text, a run that began, was tried again or ended, a question or an action that waits, a Bot that somebody named, what a check may start without asking, or the model of the new Bot. How far a run is does not matter. Look again, and use the new code.
- **After an upgrade** from a version that did not note this, each Task of a Goal counts as if you had named its Bot, so handing over the Goal leaves these where they are. The command lists them before anything changes. The upgrade stops, and changes nothing, if an open Task of yours is in a Goal that somebody outside wrote. The message names each one; cancel these with the version before, then upgrade.
- **What stays as it is:** the Task's ID, its Sessions, and a run that is under way. Both Bots keep their own conversation and notes.
- **What does not go along:** permissions. The new Bot has to be allowed to work in every project of what goes over, and it has only its own permissions there. For a part that stays with another Bot it is enough that it can see that something was handed in: `sei bot set <bot> --reads <project-id>` allows just that. The Bot sees the title of each result, and what it says only if that version was shared. When you share results later, share the part itself too: what it handed in before stays as it was. What a reviewer wrote about all of it is shown to you only, as it can quote the other project, also when this Bot asked for the review. It sees nothing of what was said there, no code, and gets no work of its own. Without it nothing goes over. If you let a check start its suggestions without asking, that ends. If you let the Bot before read the history of the Task, the new one still cannot.
- **What an agent wants to change outside:** what you approved yourself still holds, for that one action and once. What only the Bot before was allowed to have done is not sent, and the agent asks for the same action again. It asks again too if you changed the text of the work after you approved, or if its Session went on with another Task. If nobody knows whether something was sent, it is not sent again; you see it before the work goes over.

If you take a Session over and go back to an earlier point in it, the Bot is told after you give it back: how far it went back, and whether the files did too.

## Switching Agents, Deliverables & Rewinding Safely

- **Switch providers cleanly mid-conversation**: Start a plan with one coding agent and hand implementation or review to another at a clean turn boundary by starting a fresh provider session seeded with bounded recent context and on-demand history lookup. Work that a Bot leads can switch the same way, without taking it over. With `--now` the turn that runs is stopped first and the Task goes on at once. The Bot itself can move a Task that it leads to another harness, but only to one that you let it start work on, and never away from one that you chose.
- **Three-State Deliverables, Clean Context Reset & Separate Action Receipts**: Work deliverables (patches, reports, documents, or screenshots) live independently of short-lived Sessions and move through three explicit states: **`draft` → `submitted` → `verified / rejected`**. Resetting a stuck Session's context carries forward only the task definition, acceptance criteria, and verified authorized deliverables — never drafts or stale chat history. Non-rollback external side effects (such as sent emails, webhooks, or payments) are tracked separately as **Receipts** rather than recoverable checkpoints.
- **Fork & Rewind (Git and Plain Folders)**: Branch a conversation from any earlier turn or restore recoverable workspace **Checkpoints** with one click in both Git repositories and plain non-Git folders (using content-addressed snapshots without adding a hidden `.git` folder). Deleting a source Session preserves branch-point checkpoints for as long as any live fork still depends on them. Sei checks for outside edits before restoring — recovering into a separate worktree or side folder if someone else modified files. For ACP agents without native message truncation, Sei restores files from its own snapshot and rebuilds the conversation cleanly with a clear replay label.
- **Safe Destructive Cleanup**: Before archiving, deleting a workspace or worktree, or running post-merge cleanup, Sei builds a loss manifest (uncommitted edits, unpushed commits, references from other workspaces or live forks, or running agents). If anything would be lost, cleanup pauses and asks for your approval instead of deleting silently. Every cleanup records the verified actor and reason (unattributed requests are rejected), and any directory whose ownership cannot be verified is quarantined for your review rather than blocking deletion or risking accidental removal.

## How a Bot works

Each Bot has Markdown files of its own, which `sei bot files` shows and changes:

- **`AGENTS.md`** says how it works: its habits, its tone, how it reports. It goes before every turn.
- **`SOUL.md`** says what it is for. This is the specialty that you gave it.
- **`MEMORY.md`** and `memory/<topic>.md` are its notes. You change them with `sei bot memory`.
- **Any other `.md` file**, such as `style.md` or `skills/release/SKILL.md`. The Bot knows its name, and opens it when it needs it. The `description` at the head of a skill tells the Bot when.

A line in `AGENTS.md` with nothing but `@style.md` takes that file in, wherever it stands. `@style.md@3` takes in version 3 and no other. A line inside a code block does not count.

Files that several Bots use are named `shared/…` and belong to none. A Bot reads one only after `sei bot files share shared/style.md <bot>`, and that a file it may read refers to another gives it no right to that one. It gets the newest version from its next turn on, or with `--only` just the one you looked at. A skill is always shared in one version, so nobody can put other words under a name that you trusted. After `unshare`, the next turn is told that the file is gone.

- **Nothing is left out in silence.** If a file is missing, not shared, taken in by itself or too long, both the Bot and `sei bot files list` are told. Together the rules have at most 32,000 bytes.
- **The same on every coding CLI.** Sei tells the Bot what the files say, once, also after a switch or a reset. The CLI does not read an `AGENTS.md` or `CLAUDE.md` in the Bot's own folder as well. Your own settings for that CLI still count. An agent elsewhere is told none of it.
- **Only you change them.** A Bot can suggest another text for `AGENTS.md` or `SOUL.md`. `sei feed` shows you what would change, and until you answer the old text counts.
- **Rules allow nothing.** What a Bot may start, read or send is checked for each action, whatever its files say. So a change of the text neither widens nor ends what you allowed. Taking a project away does end it.
- **A Task gets only what is named.** The agent that carries out a Task goes by the rules of its own project. The Bot can add one of its files to the Task, and you see that text before you approve.

A file that you once took over with `sei bot memory import` stays what it is: Sei does not read it again.

### Edit the files with your own editor

`sei bot files folder` makes a folder with the files of all Bots and prints where it is. The files of a Bot are in `bots/<bot>/`, and those that Bots share are in `shared/`. Edit them with anything that saves plain Markdown.

- **What you save counts by itself.** Sei looks every few seconds, and before each turn of a Bot. The Bot goes by the new text from its next turn on. What changes elsewhere, for example from a paired device, is put into the folder. `sei bot files history` lists every version, and you can go back to each one.
- **Changes on both sides are put together** if they are in different places of a file. Otherwise your save stays in the folder, the text that counted before still counts, and a `file` card in `sei feed` asks which one you want. `sei bot files diff <bot>/<file>` shows the difference.
- **An editor can still have an old text.** If you save one that lacks what Sei put there since, Sei asks first.
- **Notes stay plain.** `MEMORY.md` is a list, and the notes for one project stand under a heading of their own. A note that you leave as it is keeps who wrote it. One that you change is yours from then on. Sei never makes a note of one project count for all.
- **A file that you delete is deleted**, and you can restore it. An empty file does not count. If several are gone at once, Sei asks first. Without a `SOUL.md`, a Bot starts no new work.
- **To stop, delete the whole folder.** The files stay in Sei. After you restore the Space from a backup, the folder from before is set aside and never read.

**Sei cannot tell who saved a file.** Any program that runs under your account can change this folder, also an agent that works without a sandbox. An agent in a sandbox cannot reach it, and a paired device needs `automation.manage`. Whatever the files say, they allow nothing.

`sei bot files erase <bot>/<file>` empties every version of a file for good, in [the same steps as every purge](security.md#purging). It also removes the file from the folder, with the copies that editors made beside it. An editor may still have the text open, so from then on Sei asks before it takes over anything new from this Bot's part of the folder, until you say that it need not.

## Memory & Task-Local Learnings

- **Versioned Working Memory**: Each Bot's persona (`SOUL`) and working memory (`MEMORY`) are versioned, token-budgeted, and included in Space backups. Only the Space Owner (or an approved proposal) can modify a Bot's `SOUL`, while [tidying up at night](../cli/commands.md#what-a-bot-keeps) keeps notes short without dropping rules that the owner wrote.
- **Task-Local Failure Reuse**: Within a single Task's current reset boundary, Sei can surface up to three distinct, independently verified failure notes so a retry does not repeat the same broken approach. Untrusted external messages and pull requests are structurally prevented from writing to Bot memory.

## Budgets & Quotas

- **Budgets for Tasks and Goals**: `sei tasks create` and `sei tasks update` take `--budget-usd` and `--budget-tokens`. Before each turn, Sei checks what the Task and its Goal have used. When a budget is used up, nothing more is sent and the command exits `6`. A turn under way is not cut off, so the last one can go over. Costs are what the harness estimates, also on a subscription. A turn that does not say what it cost is never counted as free: `sei tasks board` then says *at least*. Codex names no cost, so limit it by tokens. Budgets for Bots are *planned*.
- **A Day's Limit for Paid Use**: Put `api_usd_per_day = 20` in `config.toml` in the Space directory to send nothing more on a day, counted in UTC, whose turns cost that much. It counts only turns that no subscription pays for, and only those are held back. When Sei cannot tell who pays, it counts the turn.
- **Turn Limits**: Sei ends a turn when the model takes more than 5 minutes over one answer, when the whole turn takes more than 20 minutes, or when it asks the model more than 40 times. An answer that calls several tools counts once, and what a harness's own subagents ask is not counted. While a tool runs, the clock for the answer stands still. Claude Code stops by itself before the request that is too many. Codex and Pi report a request only once it is on its way or answered, so that one can still reach the model and cost something, but Sei stops the turn before its tools start. Nothing is sent again by itself. After two turns in a row in which an answer took too long, that Session starts no more turns until you go on with it from a terminal, or run its Task again with `--reviewed`. For longer work, put other limits in `config.toml`:

  ```toml
  [turn_limits]
  answer_seconds = 300
  turn_seconds = 7200
  rounds = 200
  ```

- **Two-Lane Quota Pools**: Combine personal provider subscriptions and API key pools in one workspace. Sei preserves prompt caches via sticky account routing, fails over seamlessly before the first token on transient errors, and pauses background patrols and auto-dispatched runs when subscription headroom drops below 20% so your foreground Bot turns and human-held takeover sessions keep the final 15–20% reserve.
- **Independent Cross-Provider Review**: Where you want it, or the Bot in charge finds it necessary, work is [reviewed](feed-and-tasks.md#let-another-model-look-at-it) read-only in a fresh context, preferring a different authorized provider so the agent that wrote a change does not grade its own work.
- **Pin Accounts per Project or Bot**: Assign a specific account to a project or Bot (for example, work and personal), so several accounts run in parallel without switching.
- **Quota-Bucket Cooldowns & Cache-Aware Failover**: Rate limits and hard quota exhaustion are tracked per account and provider quota bucket rather than freezing unrelated model pools on the same account, while hard exhaustion (such as exhausted monthly credits or spend caps) stops blind timed retries immediately. Switching accounts or models mid-session discards the prompt cache, so when a transient limit resets soon, Sei waits for the reset and automatically wakes parked runs instead of switching. Automatic failover only rotates at clean boundaries between authorized sibling accounts of the same model and data destination — it never switches models silently — and returns to the original account after the reset. Sei also checks quota headroom before starting delegated work.
- **Paced Resume**: When a quota resets, paused agents resume gradually in priority order, so they do not use up the new window in minutes.
- **No Silent Downgrades**: Sei checks which models and reasoning levels each CLI version and account supports. If it ever falls back to a different model or a lower reasoning level, you see a Feed notice and a permanent record.
- **Context Window Cap**: Put `context_limit_tokens = 200000` in `config.toml` in the Space directory to stay below a long-context price step. The limit holds for every Session you control: once a turn ends at or above it, the next one starts a new native session, which is told the latest part of the conversation. At least 50000 is needed.
- **Full Context Window**: If the harness says that the conversation no longer fits, and the turn had not run a tool, started other work or taken guidance, Sei sends the prompt once more to a new native session and says so. It never tries a third time. If the turn had done something, nothing is sent again.
- **Model Failures Are Told Apart**: An answer cut off at the output limit is not a full window, and leaves the native session as it is. So do a rate limit, used-up quota, a missing sign-in and an outage: Sei names the cause and what can help, and sends nothing by itself. Only the run of a Task that stopped at a usage limit goes on: at once if [another account](../cli/commands.md#when-an-account-is-at-its-limit) may pay for it, or when the limit is over. If a tool was still running when the connection broke, its result is unknown, and Sei runs nothing again.
- **Retries Never Double-Bill**: Retrying a launch that may already have started returns the original run instead of starting a second paid one.
