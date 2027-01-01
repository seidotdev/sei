# Operations

What a client can ask of a Space, by name. The [libraries](quickstart.md) take these names in `call`, and any [client for AG-UI](quickstart.md#operations-of-sei) in `forwardedProps.sei`.

- **Ask your Space what you may use.** `/ag-ui/capabilities` lists the operations that this device has the right to, in the version of Sei that runs there.
- **The right** is the one that a [paired device](../cli/commands.md#rights-of-a-device) needs. With `*` it needs it for the whole Space, and not only for a project or a Session.
- **`?` marks what you can leave out.** All other arguments are needed. Sei does not know an argument that is not listed here.
- **An answer is JSON.** It can have fields that this page does not name, and gets more of them in time. Ignore those that you do not know.
- **IDs say what they are of:** `prj_` a project, `agt_` a Bot or another agent, `ses_` the Session of an agent, `wrk_` a Task or a Goal, `wks_` a workspace, `gat_` an approval, `cpk_` a checkpoint, `evt_` an entry of the history, `srf_` a terminal, `dev_` a device.
- **What can change something needs an ID of its own,** so that it is done once: see [Requests that change something](quickstart.md#requests-that-change-something).
- **What starts work answers when the turn is over.** With `"background": true` it answers as soon as the work was accepted.
- **A path is one on the machine of the Space.** `pass_env`, and what erases history, work only there, through its [own socket](quickstart.md#clients-for-ag-ui).
- **What cannot be seen from a name:** a duration such as `every` is text, as `"30m"`. `bind`, `unbind`, `allow`, `scope`, `depends_on` and `events` are lists. `matches` has a text for each path, as `{"branch": "main"}`. `earlier` is `[["question", "answer"]]`, `off` is `true`, `tail` is a number of lines, and `env` of `tools.add` names [credentials](../cli/commands.md), never their values.
- **Times** are in UTC, such as `2026-12-24T06:25:00Z`. Costs are in millionths of a US dollar.

## What the main answers have

| Operation | In the answer |
|---|---|
| `project.list` | A list of `project_id`, `name`, `path` |
| `project.register` | `project_id`, `root_path` |
| `workspace.create` | `workspace` with `workspace_id`, `root_path`, `branch` |
| `workspace.list_files` | `entries`, each with `name`, `kind` (`file`, `folder`, `link` or `other`) and `byte_length`, and in `more` how many of them are not in it |
| `workspace.previews` | `previews`, each with `service`, `url`, `port`, `auto_open` |
| `session.list` | A list of `session_id`, `title`, `status`, `project_id`, `provider`. It has no Bots. `made` says where it comes from: `parent_agent_id`, `parent_session_id`, and `at` with the `event_id` in that history. Without a parent, nobody can prove who made it, and it can only be read |
| `session.exec`, `session.resume`, `work_item.run_again` | `session` with `session_id`, and once the turn is over `outcome` with `message` and `changed_files` |
| `agent.send` | `queue_item_id`, `status`. For a specialist also `projects`: the IDs of those that the message is about |
| `agent.queue_list` | `items`, each with `queue_item_id`, `status`, `content`, `outcome`. `needs_review` marks one whose end nobody knows, and `reason` says why |
| `agent.ask` | `answer`, in the `result` of the run |
| `bot.list` | A list of `id`, `slug`, `title`, `projects`, and `paused_at` if it is paused |
| `work_item.create` | `work_item_id` |
| `work_item.board` | A list of `id`, `title`, `lifecycle`, `runs`, each run with `run_id`, `outcome` |
| `result.list` | A list of `result`, `task`, `title`, `summary`, `state` |
| `feed.list` | `cards`, and how many `needs_you` |
| `gate.list` | A list of `gate_id`, `title`, `status`, `session_id`, `requests`, each request with `what`, `tool`, `params` |
| `estop.status` | `stops`, each with `at`, `scope`, `turns` |
| `diary.read` | `entries`, each with `seq`, `id`, `kind`, `text`; `more`, and `before_seq` for the next page |
| `diary.search` | A list of `session_id`, `event_id`, `date`, `excerpt` |
| `surface.open`, `surface.list` | `surface`, or a list `surfaces`, with `id`, `workspace_id`, `name` |
| `checkpoint.list` | A list of `id`, `kind`, `captured_at` |
| `usage.get` | `models`, each with `provider`, `model`, `input_tokens`, `output_tokens`, `cost_microusd` |
| `tool.list` | `calls`, each with `id`, `name`, `input`, `state`, `by` |
| `device.list` | `devices`, each with `id`, `label`, `scopes_json` (its rights, each a `permission` and a `target`), `last_seen_at`, `revoked_at` |
| `relay.status` | `relay`, its address, or nothing; `official`; `signed_in`; `state`: `off`, `unused` while no device is paired, `connecting`, `connected`, `refused` or `failed`, both with `why`; `endpoint_id`, by which a relay's list of allowed Spaces knows this one |
| `relay.login` | `address`, `code` and `fingerprint` to show to the Owner, and `login`, `until`, `interval` for `relay.collect`. Never put the code into the address |
| `space.address` | `link`, `paths` with `addresses` and `relay_url` |

An operation that was refused ends with [an error](quickstart.md#operations-of-sei).

## Projects

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `project.list` | query | `workspace.read` |  | The projects, each with `project_id`, `name` and `path` |
| `project.register` | command | `workspace.manage` * | `path` | Add the folder `path` on the machine of the Space. Gives the `project_id` |
| `project.remove` | command | `workspace.manage` * | `project_id` | Take a project off the list. Its files and history stay |
| `project.restore` | command | `workspace.manage` * | `project_id` | Put it back. What was archived comes back paused |
| `project.archive` | command | `workspace.manage` * | `project_id` | Stop its work and put it away. Its schedules rest, and the permissions given for it end |
| `project.adopt` | command | `workspace.manage` * | `target`, `project_id?`, `title?` | Give the Session `target`, which belongs to no project, to that project, or make its folder a new one called `title` |
| `project.settings` | command | `workspace.manage` * | `project_id`, `title?`, `harness?`, `model?`, `effort?`, `any_harness?`, `goes_on_after_limit?`, `quiet?`, `follows_pulls?`, `add_repository?`, `drop_repository?`, `instructions?`, `no_instructions?` | What new work of the project runs on, whether it goes on by itself after a usage limit, whether you hear of ordinary progress, whether agents [go on with their pull requests](../guide/feed-and-tasks.md#pull-requests-that-agents-open) in Tasks that open one from now on, and which other repositories it has: added by the path of the folder, dropped by name. `instructions` is the text that everybody who works in it is told. Without anything to change it only tells |
| `project.inspect` | query | `workspace.manage` * | `project_id` | The project's own configuration, its `config_sha256` and whether you approved it |
| `project.approve_config` | command | `workspace.manage` * | `project_id`, `config_sha256` | Approve exactly that configuration |
| `project.harness_env` | command | `system.control` * | `project_id`, `allow?` | The names of the variables that coding CLIs may receive. `allow` replaces the list |
| `project.outbound` | command | `workspace.manage` * | `project_id`, `allow?` | The credentials that Sessions in a sandbox may use, such as `llm:work:m1`. `allow` replaces the list |
| `project.results` | command | `workspace.manage` * | `project_id`, `share?`, `read?` | Whether results of its Tasks are shared with other projects, and whether its Tasks see theirs |
| `project.apply` | command | `workspace.manage` * | `project_id`, `repository?`, `line?`, `commit?` | Without `commit`, look at what was delivered and is not in the folder yet. With the `commit` of that answer, bring it in |
| `project.context` | query | `automation.manage` * | `project_id` | What there is to know about it: `instructions`, `notes`, `earlier` ones, `given_to` which Tasks, and `results` |
| `project.files` | query | `automation.manage` * | `project_id` | Every version of the `files` kept with it, and what its Tasks `delivered` |
| `project.put_file` | command | `automation.manage` * | `project_id`, `path`, `offset`, `data`, `last`, `part?`, `from?` | Keep a file there, in pieces as with `attachment.put`. `from` says where it came from. Gives the `file` with its version |
| `project.read_file` | query | `automation.manage` * | `project_id`, `file`, `offset?` | The next piece of exactly that version, as Base64 in `data`, with the `sha256` of all of it |
| `project.remove_file` | command | `automation.manage` * | `project_id`, `file` | Take out one version, or without a version all of them |
| `project.erase_file` | command | `history.purge` * | `project_id`, `file`, `step`, … | Remove what it says for good, in the steps of `diary.erase_event` |

## Bots

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `bot.list` | query | `workspace.read` * | `bot?` | All Bots, or one. `context_reset_seq` is where its conversation last started over, 0 if never. `choice` is what it runs on, `dispatch` where it may start Tasks by itself, `plugin_retry` where it may have paused work of plugins tried again, `delegation` where its Sessions may have others look into something |
| `bot.create` | command | `automation.manage` * | `slug`, `specialty`, `title?`, `harness?`, `model?`, `effort?`, `projects?` | Make a specialist. `projects` are IDs |
| `bot.change` | command | `automation.manage` * | `bot`, `change`, … | `change` is one of the rows below |
| `bot.reset_context` | command | `automation.manage` * | `bot`, `reason`, `previous_seq` | Start its conversation over. `previous_seq` is the `context_reset_seq` you saw. `CONFLICT` while a turn is open or if it was started over meanwhile |
| `bot.files` | query | `automation.manage` * | `bot?`, `path?`, `version?`, `history?`, `saved?`, `folder?` | The files of a Bot, or without one those that Bots share, and what of them goes before each turn. With `path` what one says, now or in an earlier `version`, or its `history`, or with `saved` what the folder has. With `folder` only where that folder is, and what of it was not taken over |
| `bot.change_files` | command | `automation.manage` * | `bot?`, `path`, `change`, … | `change` is one of the rows below |
| `bot.memory` | query | `automation.manage` * | `bot`, `version?`, `history?` | What a Bot keeps in mind, now or in an earlier `version` |
| `bot.change_memory` | command | `automation.manage` * | `bot`, `change`, … | `change` is one of the rows below |
| `bot.tidy_memory` | command | `automation.manage` * | `bot` | Let its model put the notes in order now |

| `bot.change` with `change` | More arguments | What it does |
|---|---|---|
| `choose` | `harness`, `model?`, `effort?` | Run it on this coding CLI |
| `projects` | `bind?`, `unbind?` | The projects that it works for |
| `evidence` | `add?`, `remove?` | The projects where it may read what was handed in for a Goal that it leads, and nothing else |
| `allow_dispatch` | `project_id`, `max_open`, `days`, `on?` | Let it start Tasks there by itself, at most so many at a time and for so long. `on` is a list such as `["codex", "claude:opus"]`; without it, this holds for what the Bot runs on now |
| `allow_plugin_retry` | `project_id`, `days` | Let it have each paused work of a plugin there tried again once, for so long |
| `allow_delegation` | `project_id`, `max_open`, `budget`, `runs?`, `days`, `on?` | Let the Sessions that work for it there have others look into something while they wait, so many at once and each within this budget. With `runs` these may also run things, in a sandbox |
| `not_on` | `project_id`, `on` | Start nothing on this one any more. The rest of what was allowed stays |
| `propose_first` | `project_id` | Withdraw all three. It only suggests again |
| `read_task` | `task_id`, `allow` | Whether it may read the history of this Task |
| `restore` | `grant_id` | Give back what an emergency stop suspended |
| `pause`, `resume` | | Stop all that it leads, or go on |

| `bot.change_files` with `change` | More arguments | What it does |
|---|---|---|
| `write` | `text`, `base` | What the file says from now on. `base` is the `version` you saw, 0 if there was none. `CONFLICT` if there is a newer one |
| `delete` | `base` | Take it away. Its versions stay |
| `restore` | `version`, `base` | As it was then |
| `share` | `version?` | Let the Bot read this file, whose `path` begins with `shared/`: always the newest version, or only this one |
| `unshare` | | Not any more |

| `bot.change_memory` with `change` | More arguments | What it does |
|---|---|---|
| `specialty` | `text` | What it is there for |
| `add` | `text`, `project_id?` | One more note |
| `import` | `text`, `file`, `project_id?` | A note for each paragraph of a text. `file` says where it is from |
| `correct` | `note`, `text` | Other words for the note with this number |
| `forget` | `note` | Without it from now on |
| `restore` | `version` | All as it was then |

## Tasks and Goals

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `work_item.board` | query | `workspace.read` * | `work_item_id?`, `event_id?` | All Tasks and Goals, or one, or those that go back to a message, with their `runs` and `origins`. For a Task `pulls` are the pull requests that its Session opened, and `group` says where it stands: `needs_you`, with `why` as `decision` or `review`; `waiting`, such as for `landing` in a merge queue or for a `limit`; `working`; `idle`; or `settled` |
| `session.outcomes` | query | `workspace.read` * | `target` | What came of the messages in a conversation. `outcomes` has one entry for each Task or Goal that goes back to a message, with the `event_id` of the message, whether it was `erased`, `title`, `state`, and the newest report as `result`. `told_in` is the message that told of it, and `wrong_since` the rejected version that makes it wrong. `led_to` lists the Tasks that go on from what this Session did. Show it beside the message and read it again when you show the conversation again |
| `work_item.goals` | query | `workspace.read` * |  | The Goals that are open, with how far they are |
| `work_item.create` | command | `automation.manage` * | `project_id`, `title`, … | Make a Task. See [below](#a-new-task) |
| `work_item.edit` | command | `automation.manage` * | `work_item_id`, `title?`, `objective?`, `done_when?`, `ongoing?`, `review?`, `verify?`, `repair_attempts?` | Change its text, whether it goes on until you end it, or whether it needs a review. A run that is under way keeps the old one |
| `work_item.update` | command | `automation.manage` * | `work_item_id`, `depends_on?`, `not_depends_on?`, `goal_id?`, `max_open?`, `max_drafts?`, `budget?`, `share_results?`, `no_goal?`, `seen?` | Change what it waits for, belongs to or may cost. With `goal_id` or `no_goal` [look first](#look-before-you-move-work). With a check, `goal_id` is the Goal it watches for from now on. `no_goal` lets a Goal without an end leave what it is a part of, and goes with nothing else |
| `work_item.copy` | command | `automation.manage` * | `work_item_id`, `title?`, `draft?` | New work with the same text |
| `session.continue` | command | `automation.manage` * | `target`, `content`, `title?`, `goal_id?`, `done_when?`, `verify?`, `repair_attempts?`, `new_session?`, `same_session?`, `dry_run?` | Make a Task that goes on from one that is done. `target` is that Task or its Session. `goes_on` in the answer has the `session_id` it goes on in, or says `because` of what it gets a new one. With `dry_run` nothing is made. Start it with `work_item.run_again`, with `on` set to `goes_on.from` if `goes_on.undelivered` is true |
| `work_item.promote` | command | `automation.manage` * | `work_item_id`, `seen?` | Make a Task a Goal, with all that it has, also while it runs. [Look first](#look-before-you-move-work). It cannot be a Task again |
| `work_item.resume` | command | `automation.manage` * | `work_item_id` | Let something go on that Sei held back by itself: a check that became [quieter](../guide/triggers.md#how-a-check-does-over-time), a suggestion that was set aside, or a schedule that stopped |
| `work_item.follow_pull` | command | `automation.manage` * | `work_item_id`, `on` | Whether its Session goes on by itself with the pull requests that it opened, now and later |
| `work_item.run_again` | command | `automation.manage` * | `work_item_id`, `harness?`, `model?`, `effort?`, `workspace_id?`, `on?`, `sandbox?`, `pass_env?`, `fresh_context?`, `reviewed?`, `background?` | Start it, for the first time or again. One that was done is open again. `on` names another Task whose files it goes on with. `fresh_context` says why the conversation starts anew |
| `run.retry` | command | `automation.manage` * | `run_id`, `pass_env?`, `background?` | Try a run that failed once more, exactly as it was |
| `work_item.schedule` | command | `automation.manage` * | `work_item_id`, and one of `cron`, `every`, `at`, `on` or `off` | Run it by itself. `zone?` goes with `cron` and `at`; `events` and `matches` go with `on`, a channel. `harness?`, `model?`, `effort?`, `workspace_id?` and `pass_env?` are for its runs |
| `work_item.approve` | command | `automation.manage` * | `work_item_id`, `version?` | Approve a draft or a suggestion, which then starts. `version` is the start of the card's `version`; what somebody outside can still add to needs it |
| `work_item.allow` | command | `automation.manage` * | `work_item_id`, `days?`, `projects?`, `on?`, `max_open?` | Let what a check suggests, or what a Goal needs, start by itself for so many days. The last three are for a Goal only |
| `work_item.complete` | command | `automation.manage` * | `work_item_id`, `version?` | Accept what it delivered. With the `version` of its card, or the `seen` of `review.get` for a Goal, only if nothing changed since |
| `work_item.cancel` | command | `automation.manage` * | `work_item_id` | End it without a result |
| `work_item.unwatch` | command | `automation.manage` * | `duty_id` | End something that a Bot looks at later. A Task has these in `waits` |
| `work_item.end` | command | `automation.manage` * | `work_item_id` | End a Goal that goes on until you end it |
| `work_item.look` | command | `automation.manage` * | `work_item_id` | Say that you looked at a Goal that stands still |
| `work_item.lead` | command | `automation.manage` * | `work_item_id`, `bot`, `also?`, `seen?` | Give it to another Bot. Without `seen`, only look at what would move. With the `seen` of that answer, and the same `also`, do it. `also` lists parts with a Bot of their own that go along. Takes `workspace.read` for the Space as well |
| `work_item.deliver` | command | `automation.manage` * | `work_item_id`, `repository?`, `to?` | Deliver the checked result to the main line, or to the branch `to` |
| `work_item.failures` | query | `automation.manage` * | `work_item_id` | What the next run is told about earlier failures |
| `work_item.note_failure` | command | `automation.manage` * | `work_item_id`, `failure_id`, `ignored?`, `says?` | Correct one of them, or leave it out |
| `work_item.submit` | command | `automation.manage` * | `program`, `project_id`, `title`, `objective?`, `done_when?` | Hand in a draft in the name of a program |
| `work_item.submitted` | query | `automation.manage` * | `program`, `work_item_id` | What became of it |
| `talk.allow` | command | `automation.manage` * | `goal_id`, or `project_id` and `other`; `look?` | Let agents [talk to each other](../guide/feed-and-tasks.md#let-agents-talk-to-each-other): all that work for a Goal, or the coordinators of two projects. With `look` it only says for whom that would be |
| `talk.end` | command | `automation.manage` * | `grant_id`, `look?` | Take that back. `messages` are those that were not over or not read; one that `stays` is covered by something else that you allowed. With `look` nothing changes |
| `talk.list` | query | `automation.manage` * | `project_id?` | What is allowed, and the newest messages with what came of them |
| `result.list` | query | `workspace.read` * | `project_id` | What Tasks found and handed in |
| `result.judge` | command | `automation.manage` * | `result`, `holds` | Say whether a result holds |
| `review.get` | query | `workspace.read` * | `work_item_id` | The independent review of a Task or a Goal. Once all of it is over, `gaps` is what it lacks, and `whole` what its lead found about all of it together |
| `review.start` | command | `automation.manage` * | `work_item_id`, `with?` | Have it reviewed, by `with` such as `claude` or `claude:opus` |
| `race.start` | command | `automation.manage` * | `work_item_id`, `with`, `from?`, `include?`, `fails_now?`, `auto_pick?`, `repair_attempts?`, `sandbox?`, `pass_env?` | Let several candidates do one Task. `with` is a list such as `["codex", "claude:opus"]`. Each works in a sandbox and knows nothing of the others, unless `sandbox` is `false` |
| `race.get` | query | `workspace.read` * | `work_item_id` | The candidates side by side, and the `version` that a choice is for |
| `race.pick` | command | `automation.manage` * | `work_item_id`, `version`, `stop_others?` | Take this candidate. `work_item_id` is that of the candidate |
| `race.unpick` | command | `automation.manage` * | `work_item_id` | Take the choice back |
| `race.auto_pick` | command | `automation.manage` * | `work_item_id`, `on` | Pick by itself if exactly one is good |

### A new Task

`work_item.create` takes `project_id`, `title` and any of these:

| Argument | What it is |
|---|---|
| `kind` | `task`, `goal`, or `check` for something that is looked at again and again. A check needs `read`, a list such as `["tickets:/open"]` |
| `objective`, `done_when` | What is to be done, and when it is done |
| `verify`, `repair_attempts` | The command that decides whether it is done, and how often it may be repaired |
| `goal_id`, `parent_id`, `depends_on` | The Goal it belongs to, the Task it is a part of, and the Tasks it waits for |
| `budget` | `{"maxUsdPerTaskEstimated": 5, "maxTokensPerTask": 200000}`, or one of the two |
| `draft`, `ongoing`, `notify` | Only a draft; a Goal that goes on until you end it; a card when it is done |
| `review`, `no_review` | An independent review is needed; you need not accept it yourself |
| `from_task_id` | For a new Goal that stands alone: the Task that works towards it from now on, which has to stand alone too |
| `repositories` | The names of the project's repositories that it works in. Without any, the project's own folder |

### Look before you move work

`work_item.promote`, and `work_item.update` with `goal_id` or `no_goal`, change what holds for the work and for all that goes along. Without `seen` nothing is changed, and the answer is:

| Field | What it is |
|---|---|
| `work` | All open work that goes along, each with `id`, `title`, `project_id`, `revision`, and how it stands `now` and `then` |
| `now`, `then` | `kind`, `parent_id`, `goal_id`, `bot_id`, `shared` (other work in the project may see its results), `budgets` (each limit by the ID of what has it, its own included) and `begins` (the Goals for which you allowed work like it to begin without asking, or the check itself if that was allowed for it) |
| `bots` | The name of each Bot in there, by its ID |
| `seen` | The code for all of this |

Show that to a person. To do it, send the same arguments again with that `seen`, and a new idempotency key. If anything of it is different by then, the call fails and nothing is changed: look again. An `update` that does both, such as `goal_id` with a `budget`, is looked at as a whole. To look and to do it both take `workspace.read` for the Space as well.

## Sessions and messages

`target` is the ID or the title of a Session, or a Bot such as `@sei`. Only a Session can be the `target` of `session.resume`, `agent.switch_provider`, `agent.fork`, `agent.rewind` and `agent.export_native`.

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `session.list` | query | `workspace.read` | `copied?` | The Sessions, newest first. `copied` also lists those of an opened copy |
| `agent.get` | query | `workspace.read` | `target` | One Session, with its `turn`, its `context` and its `inputs` |
| `session.recent` | query | `automation.manage` * | `cwd` | The last Session in a folder. Only for a program on the machine of the Space |
| `session.exec` | command | `automation.manage` * | `project_id` or `workspace_id`, `prompt`, `harness?`, `model?`, `effort?`, `attach?`, `verify?`, `repair_attempts?`, `pass_env?`, `background?` | Start a Session |
| `session.resume` | command | `automation.manage` * | `target`, `prompt`, `harness?`, `model?`, `effort?`, `attach?`, `rebuild?`, `verify?`, `repair_attempts?`, `pass_env?`, `background?` | Go on with a Session that is not at work. `rebuild` starts the conversation of the CLI anew from the history |
| `agent.send` | command | `workspace.write` * | `target`, `content`, `about?`, `attach?`, `shown?`, `urgency?`, `turn?`, `pass_env?` | Put a message in the queue. `about` goes with a message to a specialist: `{"project": …}`, `{"goal": …}` or `"nothing"`. `shown` goes with a message to a Bot: the list that the user was looking at, in its order, each entry with its `id` and the `version` that they saw, so that "the second one" means that list. `urgency` is `queued`, or `steer` for guidance to the `turn` under way. `attach` lists `{"upload": …}`, or `{"event": …, "n": …}` for a file that went with an earlier message |
| `agent.queue_list` | query | `workspace.read` | `target`, `queue_item_id?`, `wait?` | What waits, and what became of a message. With `wait`, the answer comes when that message is over |
| `agent.queue_move` | command | `workspace.write` * | `queue_item_id`, `first` or `before` | Move a message to the front, or before another one |
| `agent.queue_recall` | command | `workspace.write` | `queue_item_id` | Take a message back that was not sent yet |
| `agent.queue_send` | command | `workspace.write` * | `queue_item_id` | Send guidance that did not reach its turn as a message of its own |
| `agent.queue_resume` | command | `workspace.write` * | `target`, `reviewed?`, `discard?` | Send on after a stop. `reviewed` names the message whose end nobody knows and that you looked at; `discard` drops all that waits |
| `agent.steer` | command | `workspace.write` * | `queue_item_id`, `turn?` | Make a waiting message guidance for the turn under way. If the turn ends first, it stays as a draft |
| `session.stop` | command | `workspace.write` | `session_id`, `expected_turn_id?` | Stop the turn and what it left in the background. Takes a full ID. With `expected_turn_id`, a turn that is over is refused with `CONFLICT` and `current_turn_id` in the details, and nothing is stopped or paused. A stop button sends the turn it was shown for. An older Space ignores `expected_turn_id` and stops whatever runs, so send it only when `server_capabilities` in the answer to `session.hello` lists `session.stop.expected_turn_id` |
| `agent.ask` | observe | `workspace.write` * | `target`, `mode`, `question`, `about?`, `earlier?`, `harness?`, `model?` | Ask in private. `about` is as in `agent.send`. `mode` is `ephemeral` for a Bot, or `btw` beside any Session. Nothing is kept. `earlier` lists pairs of a question and its answer |
| `agent.switch_provider` | command | `workspace.write` * | `target`, `harness`, `model?`, `effort?`, `now?` | Go on with another coding CLI from the next turn on. With `now`, stop the turn that runs, and have its Task go on at once. For a Bot, use `bot.change` with `choose` |
| `agent.fork` | command | `workspace.write` | `target`, `at_seq`, `code?` | A new Session with the history up to there, and with the files as they were if `code` |
| `agent.rewind` | command | `workspace.write` | `target`, `at_seq?`, `preview?`, `mode?`, `undo?`, `path_version?`, `last_seq?` | Take a conversation back. `mode` is `chat`, `code` or `both`. Ask with `preview` first, and send its `path_version` and `last_seq` with the real one |
| `agent.takeover` | command | `workspace.write` | `target` | Take a Task away from its Bot |
| `agent.hand_back` | command | `workspace.write` | `target`, `held_ref` | Give it back |
| `agent.holder` | query | `workspace.read` | `target` | Whether you hold it, and the `held_ref` |
| `session.link` | command | `automation.manage` * | `session_id`, `other?`, `on?` | Let two Sessions send each other messages, or list those that can |
| `session.move` | command | `system.control` * | `session_id`, `worker` | Move a Session to another machine |
| `agent.export_native` | command | `system.control` * | `target`, `to`, `out?`, `dry_run?` | Write the conversation as a file of another coding CLI, on the machine of the Space |
| `agent.import_native` | command | `system.control` * | `from`, `path`, `project_id`, `workspace_id?`, `bot?` | Take in a conversation of a coding CLI |
| `usage.get` | query | `workspace.read` | `target?`, `provider?`, `by?`, `project_id?`, `since?` | What was used. `by` is `model`, `day`, `project`, `goal`, `task` or `purpose`. By `project`, each has `part`: `coordination` or `execution`. `since` is a day, such as `2026-12-30` |
| `account.list` | query | `workspace.read` * |  | The accounts of coding CLIs, and when their limits end |
| `account.rotate` | command | `access.manage` * | `harness` | Go on with the next account |
| `account.reopen` | command | `access.manage` * | `harness`, `account?` | Use an account again before its limit ends |

## What waits for you

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `feed.list` | query | `workspace.read` | `filter?`, `limit?` | The cards. `filter` is `needs-you` or `all`. See [below](#answer-a-card) |
| `feed.watch` | observe | `workspace.read` | `cards?`, `filter?`, `limit?` | With `"cards": true`, the same as `feed.list` in `dev.sei.feed.cards`, now and each time that it changed. `dev.sei.feed.notice` tells what is worth a notice, also without `cards` |
| `feed.respond` | command | `gate.approve` | `card_id`, `version`, `choice`, `note?` | Answer a card |
| `gate.list` | query | `workspace.read` * | `gate_id?`, `pending?` | What agents asked to do, or asked you |
| `gate.resolve` | command | `gate.approve` | `gate_id`, `answer`, `note?` | `answer` is `approve` or `deny`, or for two Goals that contradict each other the ID of the one that goes on, or `both`. The answer to a question goes in `note`. To `approve` the card of a Bot that fails each time starts its conversation over, and takes `automation.manage` for the Space as well, as `bot.reset_context` does |
| `feed.guesses` | query | `automation.manage` * |  | How often an optional guess would have been right |
| `attention.get` | query | `workspace.read` * |  | Whether you are away, and what happened meanwhile |
| `attention.set_mode` | command | `access.manage` * | `mode`, `budget_microusd?`, `max_workers?` | `active`, or `afk` with what may be used while you are away |
| `estop.trigger` | command | `workspace.write` * | `goal_id?`, `project_id?`, `wait?` | Stop everything, one Goal, or pause one project. With `"wait": false` it answers as soon as the stop is in force |
| `estop.status` | query | `workspace.read` * |  | The stops in force, and [the state of each turn](quickstart.md#terminals-and-files) |
| `estop.release` | command | `access.manage` * | `at`, `goal_id?`, `project_id?`, `restore?` | End the stop that you looked at, which `at` names. `restore` lists the permissions that come back |

### Answer a card

A card has a `card_id`, a `title`, a `kind`, whether it `needs_you`, and its `options`. Show the `label` of each option and send its `id` as `choice`. An option with `refused` cannot be chosen, and says why. Send the `version` of the card that you showed: if it has changed since, you get `409`, and the user has to look again. Every `kind` can be answered like this, also one that your client does not know.

## History

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `session.attach` | observe | `workspace.read` | `target`, `cursor?`, `input?`, `follow?` | Everything that a Session does, as Sei has it. `cursor` goes on where you were. It ends with what is there now, or with `"follow": true` when the turn under way is over. In `watch` it goes on |
| `session.follow` | observe | `workspace.read` | `target`, `cursor?`, `input?` | The same as a [conversation](quickstart.md#operations-of-sei) |
| `watch` | observe | `workspace.read` | `resources` | Several of `feed.watch`, `session.attach` and `panel.open` [in one](quickstart.md#operations-of-sei) |
| `diary.read` | query | `workspace.read` | `session_id`, `query?`, `after_seq?`, `before_seq?`, `date_from?`, `date_to?`, `limit?` | Entries of one Session, newest first |
| `diary.event_payload` | query | `workspace.read` | `session_id`, `event_id`, and one of `offset`, `tail` or `grep` | A part of one entry: from a byte on, its last lines, or the lines with a text |
| `diary.search` | query | `workspace.read` | `query`, `session_id?`, `from?`, `to?`, `limit?` | Search all Sessions, or one |
| `debug.replay` | query | `workspace.read` | `target` | Whether the history still gives the same outcomes |
| `trace.inspect` | query | `workspace.read` * | `of`, `limit?` | What a Session, a run or a Task spent its time on |
| `corpus.export` | command | `system.control` * | `format`, `project_id?`, `out` | Write conversations as examples. `format` is `sft`, `dpo` or `eval`, `out` a new folder on the machine of the Space |
| `agent.purge` | command | `history.purge` * | `target`, `step`, … | Erase a Session for good, [in three steps](#erase-something-for-good) |
| `diary.erase_event` | command | `history.purge` * | `event_id`, `step`, … | The same for one entry |
| `bot.erase_file` | command | `history.purge` * | `bot?`, `path`, `step`, … | The same for a file of a Bot, or for a shared one |

### Erase something for good

1. `"step": "review"` changes nothing. It gives the `scope` with all that would be erased, and its `scope_sha256`.
2. `"step": "allow"` with that `scope_sha256` gives a permission with an `id`, for 15 minutes. `vendor_transcripts` also erases what the coding CLI keeps itself.
3. `"step": "run"` with the `scope_sha256`, and the `id` as `grant`, erases it. Send the same again until `finished` is true.

This works only on the machine of the Space itself. The last two need `"interactive": true`, which says that a person looked at the scope and decided. `shared` also erases what other Sessions took over from this one.

## Files and terminals

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `file.open` | query | `workspace.read` | `session_id`, `event_id`, `attachment?` | Open a file [to read it](quickstart.md#terminals-and-files) |
| `file.start` | command | `workspace.write` | `name`, `byte_length`, `sha256` | Announce a file that you send |
| `file.status` | query | `workspace.write` | `resource_id` | How much of it is there |
| `file.commit` | command | `workspace.write` | `resource_id` | Check it, and get its `upload` |
| `file.cancel` | command | `workspace.write` | `resource_id` | Drop it |
| `attachment.put` | command | `workspace.write` | `name`, `offset`, `data`, `last`, `part?` | Send a file in pieces without `PUT`. `data` is Base64. The first answer gives the `part` for the next pieces |
| `surface.list` | query | `terminal.read` |  | The terminals that are open |
| `surface.open` | command | `terminal.write` * | `workspace_id`, `name?`, `keep?`, `pass_env?` | Open one. `keep` leaves it open when the workspace is settled. With `session` instead of `workspace_id` it is the own screen of a coding CLI, only on the machine of the Space |
| `surface.follow` | observe | `terminal.read` | `surface_id`, `cols?`, `rows?` | See it, and get what you type with |
| `surface.input` | command | `terminal.write` | `surface_id`, `generation`, `seq`, `data` | [Type](quickstart.md#terminals-and-files). Also takes `workspace.write` for the whole Space |
| `surface.resize` | command | `terminal.write` * | `surface_id`, `cols`, `rows` | Set its size |
| `surface.close` | command | `terminal.write` * | `surface_id` | End it |

## Workspaces and checkpoints

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `workspace.create` | command | `workspace.manage` * | `project_id`, `title?`, `checkout?`, `base?`, `repos?`, `worker?` | `checkout` is `local`, `worktree`, `sandbox`, `dir` or `task_folder`; `worker` goes with `sandbox` |
| `workspace.sandbox` | query | `workspace.manage` * | `workspace_id` | What a Session in this sandbox can reach |
| `workspace.list_files` | query | `workspace.read` | `workspace_id`, `path?` | What is in one folder of it: see [below the terminals](quickstart.md#terminals-and-files) |
| `workspace.open_file` | query | `workspace.read` | `workspace_id`, `path` | Open a file of it to read it |
| `workspace.previews` | query | `terminal.write` | `workspace_id` | The pages of [the services that run there](quickstart.md#pages-of-a-service) |
| `workspace.settle` | command | `workspace.manage` * | `workspace_id` | End what runs there |
| `workspace.archive` | command | `workspace.manage` * | `workspace_id`, `reason`, `force?` | Remove its own checkout. Without `force`, only if nothing is lost, which `losses` names |
| `workspace.inspect_hooks` | query | `workspace.manage` * | `workspace_id` | The commands that its configuration runs, and whether you approved them |
| `workspace.approve_hooks` | command | `workspace.manage` * | `workspace_id`, `config_sha256` | Approve exactly those |
| `checkpoint.list` | query | `workspace.read` | `workspace_id` | The snapshots of its files |
| `checkpoint.diff` | query | `workspace.read` * | `from`, `to?` | What changed between two of them, or up to now |
| `checkpoint.create` | command | `workspace.manage` * | `workspace_id`, `session_id?`, `note?` | Take one now |
| `checkpoint.rollback` | command | `workspace.manage` * | `checkpoint_id` | Put the files back. What is there now is kept as another checkpoint |

## Panels and tools of your application

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `panel.open` | query | `workspace.read` | `plugin_id` and `panel`, or `from` and `to?`, or `gate_id`, or `panel_id` | [Show a panel](quickstart.md#panels) |
| `panel.list` | query | `workspace.read` | `target` | The open panels of an agent |
| `panel.edit` | command | `workspace.write` | `panel_id`, `changes`, `draft_id` or `revision`, `settles?` | Keep what the user filled in |
| `panel.draft` | query | `workspace.write` | `panel_id` | All of that as JSON |
| `panel.clear` | command | `workspace.write` | `panel_id`, `draft_id?` | Take it out |
| `panel.move` | command | `workspace.write` | `panel_id`, `revision`, `to` | Describe it in another version, such as `a2ui@1.0` |
| `panel.allow` | command | `gate.approve` | `target`, `panel_id`, `allow`, `to` | Let an agent get all of its data with each message |
| `panel.close` | command | `workspace.write` | `panel_id` | Close it |
| `tool.list` | query | `workspace.read` | `target` | [What an agent waits for](quickstart.md#tools-of-your-application) |
| `tool.take` | command | `workspace.write` | `call_id`, `tool?` | Take a call for this device |
| `tool.answer` | command | `workspace.write` | `call_id`, `status`, `content?`, `error?` | `status` is `done`, `failed`, `refused` or `unknown` |
| `tool.allow` | command | `workspace.write` | `call_id`, `device_id?` | Let another device carry it out |
| `tool.settle` | command | `workspace.write` | `call_id`, `done` | Say whether a call was done that never got its answer |

## Shared tool servers

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `tools.list` | query | `system.control` * |  | The MCP servers that Sei runs for all agents |
| `tools.add` | command | `system.control` * | `name`, `projects`, `command` or `credential`, `env?` | Add one. `command` is a list |
| `tools.look` | command | `system.control` * | `server` | What it offers now, and the `seen` that an approval is for |
| `tools.approve` | command | `system.control` * | `server`, `seen`, `tools?` | Approve all of it, or the `tools` named |
| `tools.remove` | command | `system.control` * | `server` | Remove it |

## Channels

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `channel.list` | query | `automation.manage` * |  | The channels and their threads |
| `channel.connect` | command | `automation.manage` * | `credential`, `project_id`, `bot?`, `allow?` | Connect one. `allow` lists the senders whose Tasks need no sandbox |
| `channel.remove` | command | `automation.manage` * | `channel_id` | Disconnect it |
| `channel.messages` | query | `automation.manage` * | `thread_id` | What Sei sent in a thread, and what became of it |
| `channel.events` | query | `automation.manage` * | `channel_id` | The last 50 events that came in, and what each one became |
| `channel.reply` | command | `automation.manage` * | `thread_id`, `text` | Send a reply |
| `channel.cancel` | command | `automation.manage` * | `message_id` | Take back what was not sent yet |
| `outbound.list` | query | `automation.manage` * |  | What was sent out and is not known to have arrived |
| `outbound.settle` | command | `automation.manage` * | `operation_id`, `arrived` | Say whether it did |

## Plugins

[Plugins](../plugins/write.md) belong to one project.

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `plugin.list` | query | `plugin.manage` * | `project_id` | What is installed, chosen and decided |
| `plugin.look` | command | `plugin.manage` * | `path`, `project_id` | What a package on the machine of the Space asks for, and its `digest` |
| `plugin.decide` | command | `plugin.manage` * | `path`, `project_id`, `digest`, `publisher`, `approve` | Install exactly that package, or refuse it. `publisher` is the key it is signed with, or `null` if it is not signed |
| `plugin.update` | command | `plugin.manage` * | `path`, `project_id` | Take a newer one that asks for nothing new |
| `plugin.refuse` | command | `plugin.manage` * | `project_id`, `digest` | Refuse a version that is installed |
| `plugin.follow` | command | `plugin.manage` * | `plugin_id`, `on` | Whether updates that ask for nothing new are taken |
| `plugin.remove` | command | `plugin.manage` * | `plugin_id` | Remove it. Its notes are kept |
| `plugin.bind` | command | `plugin.manage` * | `plugin_id`, `capability`, `version`, `instead?` | Use this plugin for something that it offers |
| `plugin.unbind` | command | `plugin.manage` * | `project_id`, `capability`, `version` | Use none |
| `plugin.calls` | query | `plugin.manage` * | `project_id` | What was called, by whom, and how it ended |
| `plugin.on` | command | `plugin.manage` * | `plugin_id`, `workflow`, `version`, `channel_id`, `events`, `matches?`, `starts?` | Start one of its workflows for events of a channel. `starts` lets it start Tasks |
| `plugin.off` | command | `plugin.manage` * | `rule_id` | End that |
| `plugin.flows` | query | `plugin.manage` * | `project_id` | These rules, and the workflows under way |
| `plugin.hook` | command | `plugin.manage` * | `plugin_id`, `hook` | Ask it before something is sent out |
| `plugin.unhook` | command | `plugin.manage` * | `hook_id` | No longer |
| `plugin.hooks` | query | `plugin.manage` * | `project_id` | What is asked |
| `plugin.allow` | command | `plugin.manage` * | `plugin_id`, `request`, `credential`, `matches?` | Let it make a request to an outside service |
| `plugin.disallow` | command | `plugin.manage` * | `permission_id` | No longer |
| `plugin.requests` | query | `plugin.manage` * | `project_id` | What is allowed, and what was sent |
| `plugin.panels` | query | `workspace.read` * |  | The panels that can be shown |
| `plugin.panel` | query | `workspace.read` * | `plugin_id`, `panel` | One panel as plain JSON, for a client without A2UI |
| `plugin.press` | command | `workspace.write` * | `button_id`, `fields?` | Press a button of that |
| `plugin.kept` | query | `plugin.manage` * | `project_id` | Notes of plugins that were removed |
| `plugin.restore` | command | `plugin.manage` * | `plugin_id`, `from` | Give them to a plugin that is installed |
| `plugin.clear` | command | `plugin.manage` * | `plugin_id` | Delete the notes of a plugin |

`plugin.decide`, `plugin.update`, `plugin.refuse` and `plugin.remove` first end what the version that goes was doing. Where something of it did not end in time, `not_seen_gone` in the answer says what. What you asked for is done all the same.

## Devices, machines and the Space

| Operation | Kind | Right | Arguments | What it does |
|---|---|---|---|---|
| `device.list` | query | `access.manage` * |  | The paired devices, also those that were shut out, and what each may do. `way` is how a device is connected now: `lan`, `tailscale`, `direct`, `relay`, or nothing. `needs_pairing` is true for one that was paired before an upgrade changed its kind of key; it keeps all that it had, and connects again once an invitation has replaced it. |
| `device.pair_create` | command | `access.delegate` | `allow?`, `scope?`, `label?`, `worker?`, `replace?` | An invitation as a `link`, which works once for 5 minutes. `allow` lists [rights](../cli/commands.md#rights-of-a-device), or is `["all"]`; `scope` lists projects and Sessions. `worker` invites a machine that runs Sessions. `replace` is the ID of a device with `needs_pairing`: a device of the same kind that uses the invitation goes on as that one, with its name and rights. Only the Space's own machine can do that |
| `device.set_access` | command | `access.manage` * | `device_id`, `allow`, `scope?` | Give it other rights |
| `device.revoke` | command | `access.manage` * | `device_id`, `reason?` | Shut it out. `reason` can be `lost_device` |
| `push.status` | query | `workspace.read` |  | Which devices get [notices while they sleep](../push.md), and in `off` why none are sent. A device only sees itself |
| `push.register` | command | `workspace.read` | `provider`, `token`, `push_key` | Only for the calling device: begin to send it notices. `provider` is `apns` or `fcm` |
| `push.confirm` | command | `workspace.read` | `challenge` | Give back what came to the phone |
| `push.unregister` | command | `workspace.read` | `device_id?` | Send this device no more. On the Space's machine, name one |
| `space.address` | query | `system.control` * |  | How devices reach this Space |
| `space.set_relay` | command | `system.control` * | `url` | Use another relay |
| `relay.status` | query | `system.control` * |  | Which relay this Space uses and how that goes |
| `relay.login` | command | `system.control` * |  | Ask for a code with which the Owner lets this Space use the official relay |
| `relay.collect` | command | `system.control` * | `login`, `until`, `interval?` | Wait until the Owner has confirmed that code, and use the relay from then on. The arguments are from the answer of `relay.login`. Ask again with the same ones if this breaks off |
| `relay.logout` | command | `system.control` * |  | Leave the official relay. Everything that is paired stays |
| `telemetry.status` | query | `system.control` * |  | Whether Sei [tells its makers how this Space is used](../cli/commands.md#product-telemetry): `active`, and in `stopped_by` each `reason` why not |
| `telemetry.preview` | query | `system.control` * |  | The same, with all that waits to be sent as `events`. It sends nothing |
| `telemetry.set` | command | `system.control` * | `on` | Turn it on or off for this Space |
| `telemetry.told` | command | `system.control` * |  | The `notice` of `telemetry.status` was shown to the Owner. Nothing is counted before |
| `update.status` | query | `system.control` * |  | [Which version this Space uses and what is known about others](../cli/commands.md#newer-versions): `policy`, `channel`, `found`, `ready`, `withdrawn`, in `going` how far a download is, in `waits` why one that is `ready` did not take over by itself yet, and in `stopped_by` each `reason` why it does not look by itself |
| `update.check` | command | `system.control` * |  | Look now. It downloads nothing |
| `update.prepare` | command | `system.control` * | `version?`, `agree?`, `from?` | Begin to download one and check it. It goes on after the answer; look at `going` |
| `update.approve` | command | `system.control` * | `version?`, `agree?`, `from?` | Let the one that is `ready` take over within 10 minutes. The answer names its `program`; run `daemon upgrade` with that |
| `update.set` | command | `system.control` * | `policy?`, `days?`, `channel?` | Choose what this Space does by itself |
| `update.told` | command | `system.control` * |  | The `notice` of `update.status` was shown to the Owner. It does not look before |
| `worker.list` | query | `system.control` * |  | The machines that run Sessions. `update` says how far a change of its version of Sei is |
| `worker.drain` | command | `system.control` * | `worker`, `undo?` | Give one no more turns |
| `worker.update` | command | `system.control` * | `worker?` | Have it, or all that allow it, take the version of Sei that this Space has. It goes on after the answer |
| `worker.remove` | command | `system.control` * | `worker`, `force?` | Let it go |
| `provider.list` | query | `daemon.read` * |  | The coding CLIs and whether they are installed |
| `provider.check_updates` | query | `daemon.manage` * |  | Whether there are newer ones |
| `provider.install` | command | `daemon.manage` * | `name` | Install one |
| `provider.update` | command | `daemon.manage` * | `name` | Update it |
| `provider.manage` | command | `daemon.manage` * | `name`, `stop?` | Have Sei keep [a copy of its own](../cli/commands.md#a-copy-that-sei-keeps), or no longer begin with it. It answers when that was tried, which can take minutes. `kept` in `provider.list` says how it is |
| `provider.check` | command | `system.control` * | `harness`, `project_id?` | Try out whether Sei can control it |
| `protocol.list` | query | `system.control` * |  | The versions of protocols that this Space speaks |
| `protocol.use` | command | `system.control` * | `protocol`, `version` | The one for clients that name none |
| `protocol.stop` | command | `system.control` * | `protocol`, `version` | Give nothing new to it |
| `protocol.withdraw` | command | `system.control` * | `protocol`, `version` | Take it out at once |
| `protocol.restore` | command | `system.control` * | `protocol`, `version` | Have it back |
| `daemon.status` | query | `daemon.read` * |  | Whether it is offline, what is wrong with its storage, and as `program` which version serves the Space: `version`, `path` and `installed_by`, which is `cargo`, `homebrew`, `sei` or `null` |
| `daemon.db_verify` | query | `system.control` * |  | Whether the database and the files are whole |
| `daemon.db_backup` | command | `system.control` * | `path` | Copy the database to a new file on the machine of the Space |
| `daemon.start` | command | `system.control` * | `generation`, `offline?` | Keep the daemon running, or take it off the public network |
| `daemon.stop` | command | `system.control` * | `generation` | Stop it. `generation` is the `launch_generation` of `daemon.status` |
| `session.ping` | query | `daemon.read` * |  | Nothing. Tells whether the Space is there |
