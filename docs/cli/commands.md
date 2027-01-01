# CLI Reference

Every runtime role and day-to-day command lives inside the single `sei` binary.

## Daemon & Worker

You rarely start the daemon yourself. The first local command that needs it starts one in the background, and every terminal on the machine shares it. A daemon started this way exits once no client, task or other reason keeps it running. `sei --help` and `sei --version` never start or contact it.

| Command | Description |
|---|---|
| `sei daemon start` | Start the daemon, or keep an already running one, until you stop it |
| `sei daemon stop` | Stop the daemon of the selected Space |
| `sei daemon status` | Report whether the daemon runs, without starting it, and what is wrong with its storage, if anything is. [What it wrote down](../troubleshooting/index.md#what-the-service-wrote-down) is in `daemon.log` in the Space's directory |
| `sei daemon db backup <path>` | Write a copy of the database as it is now to a new file. Work goes on meanwhile. Attachments and archived history are not in it: keep a copy of the Space's `blobs` directory with it, or use [`sei space export`](#moving-copying-and-recovering-a-space), which puts everything into one encrypted file |
| `sei daemon protocols [--json]` | List the protocols that other applications can speak with this Space, such as `ag-ui@1.0`, and the ways to describe panels, such as `a2ui@1.0`, by version: whether each is available, which one is for applications that name none, and how many answers use it now |
| `sei daemon protocols use <name>@<version>` | Make this version the one for applications that name none, from their next request on. If it does not start, nothing changes |
| `sei daemon protocols stop <name>@<version>` | Give nothing new to this version. What is only watched ends at once, so that it can be watched again through another version. Turns are told to their end. Refused while paired devices have no other version that they could use |
| `sei daemon protocols withdraw <name>@<version>` | Take this version out at once, such as when it is not safe. Every answer through it is cut off, also when that leaves devices without a way in, which the command then lists. The work itself goes on. It stays out, also after a restart, until `restore`. The commands of `sei` on this machine never need it |
| `sei daemon protocols restore <name>@<version>` | Have a version back that was stopped or withdrawn |
| `sei daemon db verify [--json]` | Check that the database, up to 500 of the stored files and the newest [automatic backup](../guide/security.md#automatic-backups) are whole, and that no attachment is missing. Exits `1` if something is damaged. That all is whole does not show that it is the latest state |
| `sei daemon upgrade [--wait <seconds>]` | After you install a new version of Sei, let it take over from the running daemon. Sei first tries the upgrade on a copy of the Space's data; if that fails, nothing changes. Running turns and background jobs go on under the new version, in the same processes; with `--wait`, they get that long to end first, and no new turn starts meanwhile. Commands and queued inputs wait for the moment the switch takes. If the new version cannot take over, the old one goes on; if it fails later than that, the next command starts Sei again, and turns that still run are picked up. Repository services stop, as with `sei daemon stop`. Run it where the variables that your projects receive are set, because the new daemon takes them from there. If no daemon runs, it only notes that this version opens [the Space](#which-version-opens-a-space) from now on. An older version of Sei changes nothing in a Space that a newer one upgraded: it says so and exits with `5` |
| `sei daemon start --hold` | Start the daemon, and stay until it stops. If this command ends first, the daemon goes on. It is for [Windows](../getting-started/install.md#windows), where WSL ends a Linux in which no command runs |
| `sei daemon start --no-worker` | Give the Space's own machine no Sessions from now on, only the turns of Bots, as `sei worker drain local` does |
| `sei daemon start --revoke <dev-id>...` | Revoke these devices before any device can connect, such as a phone that was lost while this Space was off. On a daemon that runs already, it is done at once. Exits with an error if there is no such device |
| `sei daemon start --offline` | Keep Sei off the public network until the daemon stops, also after `sei daemon upgrade`: it installs, updates and looks up nothing, uses no relay, opens no public address, and leaves channels and credentials for outside services unused. Your devices on the local network or Tailscale still reach it. On a daemon that runs already, all of this ends at once. To make it permanent, put `offline = true` in `config.toml` in the Space directory. Sei never writes that file, and does not start while it holds a setting it does not know. A coding CLI still contacts its own model provider |
| `sei worker invite [--name <name>] [--json]` | Invite a machine to run Sessions for this Space: prints a link that works once, for 5 minutes. The machine gets no access to the Space's history, settings or credentials, and can use no other command on it. How it works is in [Multi-Machine Setup](../multi-machine/overview.md) |
| `sei worker join <link>\|- [--state-dir <dir>]` | On that machine: accept the invitation. With a link from `sei space link`, it finds the Space again that it works for already. `-` reads the link from stdin. All its files go in `<dir>`, by default `worker` in Sei's directory |
| `sei worker run [--state-dir <dir>] [--turns <n>] [--max-cpus <n>] [--max-ram <gib>] [--gpus <n,n>]` | On that machine: run Sessions until it is stopped, at most `<n>` turns at once. All of them together use no more processors and memory than you say, which needs a systemd user manager; without one it does not start. They see no graphics card except the NVIDIA cards you number. Exits with an error once the Space has removed it |
| `sei worker bootstrap ssh://<user>@<host> [--name <name>] [--binary <file> [--sha256 <sum>]]` | Do all three over SSH. Without `--binary` it copies this Sei, if both machines are of the same kind |
| `sei worker list [--json]` | List the machines: whether each is connected, what it runs, what it has, its version of Sei, how far a change of that is, and why it is not used, if so |
| `sei worker update [<name>]` | Have this machine, or all that are connected, take [the version of Sei that this Space has](../multi-machine/overview.md#keeping-the-version-of-sei-the-same), one after the other. They have to allow it |
| `sei worker allow-updates [--preview] [--least <version>] [--agree <version>] [--off] [--state-dir <dir>]` | On that machine: let it take the signed versions of Sei that its Space names, or none any more with `--off`. `--least` refuses any below that one. `--agree` agrees to what one asks for that the one in use did not have |
| `sei worker drain <name>\|local [--undo]` | Give a machine no more turns, or some again. `local` is the Space's own machine |
| `sei worker remove <name> [--force]` | Let a machine go. What is only there comes here first, and its copies are removed. `--force` does it even if the machine is at work or away |

## Spaces & Pairing

Each Space keeps its data in one directory, and one machine can run several Spaces side by side. Sei uses `--home <path>` when given, then the `SEI_HOME` environment variable, then `~/.sei`. An explicit directory that cannot be used is an error; Sei does not fall back to the default.

```sh
sei --home ~/.sei-work daemon start
sei --home ~/.sei-work daemon status
```

### Which Version Opens a Space

A machine can have several versions of Sei, such as one from Homebrew and one that you built. Each Space keeps the one it has, noted in `program.json` in its directory, so to try a new version in one Space changes no other.

- **Whichever `sei` you call,** it starts the version of the Space. `sei daemon status` shows its path and version, and whether Homebrew or Cargo installed it, if that can be told.
- **To have another version open a Space,** run `sei daemon upgrade` with that one. You can go back in the same way, unless the newer one changed the database.
- **When an installer replaces the program** in the same place, as `cargo install` and `brew upgrade` do, the Space goes on with the new one at its next start. Sei never writes to a program that something else installed.
- **If that is not certain,** no version opens the Space: `program.json` is gone or damaged, the program that it names is gone, or an earlier version, which wrote no such file, used the Space last. The error says so, and `sei daemon upgrade` settles it. After [a new version that did not work](#how-a-new-version-takes-over), it also says what else mends that.

| Command | Description |
|---|---|
| `sei device pair [--scope <id>,...] [--allow <right>,...] [--label <name>] [--json]` | Invite one device: prints a link, and a QR code in a terminal. It works once, for 5 minutes, and is gone after five wrong tokens. Whoever has it gets access, so do not post it anywhere. The link says where this Space is, and names its [relay](../relay.md) if it has one. `--scope` gives access to only the projects and Sessions with these full IDs; such a device can read, stop, take inputs back, fork and rewind there, but cannot have anything run. `--allow` gives exactly the [rights](#rights-of-a-device) that you name, or `all`, instead of the usual ones. Only your own devices can be paired; another `--preset` than `owner` is refused |
| `sei device pair --replace <dev-id> [--json]` | Let a device that was paired [before an upgrade](../troubleshooting/index.md#after-an-upgrade-from-01) in again, as the one it was. It keeps its name, its rights and all that it set up or approved. The device that uses the link has to be of the same kind. For a Worker, use the link with `sei worker join`: its workspaces stay |
| `sei device list [--json]` | List paired devices, also the revoked ones. A device that is connected shows how: on the local network (`lan`), over `tailscale`, `direct` over the internet, or through a `relay`. The others show when they were last connected, or that they have to be paired again |
| `sei device access <dev-id> --allow <right>,... [--scope <id>,...]` | Give a paired device exactly these [rights](#rights-of-a-device) from now on. Its connection ends, and what it follows ends with it. It comes back with the new rights |
| `sei device revoke <dev-id> [--reason lost_device\|manual_revoke\|rotated]` | End a device's access, and that of every device it let in. It is disconnected within a second and cannot come back. Turns that run go on; its inputs that still wait are paused, and are never sent. Whatever may be done without asking because this device said so ends too: by a Bot, by a check, with [credentials that Sei keeps](#credentials-that-sei-keeps), and in requests of plugins. An answer in a channel that it wrote or approved, and that has not gone out, stays here. A Task or a check that it gave a [schedule](#scripting-mcp--acp) stops running by itself, and a card in `sei feed` asks you whether it goes on. Everything else that it set stays, so look through it after you lost a device: plugins that it installed or turned on, with what starts them, whether a [race](#races) picks its winner by itself, the environment variables that agents get, and what a Bot may read |
| `sei space add <link> [--name <name>] [--label <name>]` | On the other machine: accept the invitation and keep that Space as `<name>`. A link from `sei space link` gives a Space that is paired already its new address. If the Space has to be paired again after an upgrade, use the same name |
| `sei space list` | List the Spaces this machine is paired with, and their addresses |
| `sei space remove <name>` | Forget a paired Space on this machine. Revoke this device there as well |
| `sei host ping <name>` | Try each address of a paired Space and its relay by itself, and say whether it answers. Then connect, and say which way that took |
| `sei --host <name> <command>` | Run a command on a paired Space. Exits with `3` for what this device was not given, or what is only done on that machine |
| `sei space switch <name>` | Use that paired Space for every command without `--host`. `sei space switch local` goes back to the one on this machine |
| `sei space set-relay <url>` | Reach this Space through another relay from now on. Nothing changes if that relay does not answer. Devices and Workers that are connected follow at once. For one minute the Space also answers at the earlier relay, for those that come back there. After that they learn the new one on the same network or over Tailscale, or need the link from `sei space link` |
| `sei space retry <name>` | On the other machine: look for a paired Space at the official relay too, once, such as after `sei relay login` was run there while this machine was away. By itself Sei goes to no relay that the Space did not name |
| `sei relay login` | Let this Space use the free [official relay](../relay.md#the-official-relay). Prints an address, a code and a fingerprint of the Space. Open the address in any browser, also on another device, sign in there, and enter the code. Go on only if that page shows the same fingerprint. The Space then uses that relay at once, also in place of one that `set-relay` or `config.toml` names. Devices never sign in, and those that are paired need no new pairing |
| `sei relay logout` | Leave the official relay, and delete the sign-in from this machine. For one more minute the Space tells devices there how it is reached now. Paired devices stay, and reach the Space directly or through a relay of your own |
| `sei relay status [--json]` | Show which relay this Space uses, whether you signed in, whether it is connected, and the Space's `endpoint ID`. A relay that serves only certain Spaces needs that ID in its list |
| `sei web [--port <port>]` | Open this Space in a browser on this machine, without the internet and without a sign-in. **There is no built-in page yet, so for now the command only says that.** The page is at `http://127.0.0.1:7346`, for this machine only, until you end the command. A browser is paired like any other device, once, with the link that the command prints, and you can revoke it alone. A browser knows a device by its port too, so keep to one `--port`. From another machine, forward the same port: `ssh -L 7346:127.0.0.1:7346 <host>` |
| `sei space link` | Print where this Space is now, signed, for a paired device that lost it. It lets nobody else into the Space. If the Space uses a relay, whoever has the link can use that relay for 5 minutes, so do not post it anywhere |

A device that you pair without `--allow` can read and search Sessions, follow them, stop them, take waiting inputs back, take a Task over and hand it back, fork a conversation and rewind. In a [sandbox workspace](#sandboxes), or with access to the whole Space, it can also send inputs, steer, reorder and release the queue, and switch harness. With access to the whole Space it can see the projects, the board of Tasks, how the candidates of a race compare, reviews, shared results, open approvals and what a snapshot changed. It can also list and revoke devices, see the daemon's status, and install or update coding CLIs. It cannot add projects, create workspaces or run Tasks until you give it that right.

#### Rights of a device

| Right | What it allows | Without `--allow` |
|---|---|---|
| `workspace.read` | Read projects, Sessions, Tasks and the Feed | yes |
| `workspace.write` | Prompt, steer and stop Sessions | yes |
| `gate.approve` | Answer cards and approvals | yes |
| `terminal.read`, `terminal.write` | Watch terminals; open them, type in them and open the pages of a workspace's own services | yes |
| `daemon.read`, `daemon.manage` | See the daemon's status; install and update coding CLIs | yes, for the whole Space |
| `access.manage` | List and revoke devices, take rights away from them, end an emergency stop | yes, for the whole Space |
| `workspace.manage` | Add and remove projects, create workspaces, approve repository hooks, take and restore snapshots | no |
| `automation.manage` | Create and run Tasks, Goals, races and reviews, and manage Bots, schedules and channels | no |
| `plugin.manage` | Approve, connect and update plugins | no |
| `access.delegate` | Pair another device, with no more than its own rights | no |
| `system.control` | Settings of the Space, shared tools, remote Workers, backups, exports, and starting or stopping the daemon | no |
| `history.purge` | Purge history for good. `all` does not include it | no |

With `--scope`, only the rights to read, write, approve, use terminals and pair can be given. All others are for the whole Space.

A device that lets another one in answers for it. When it is revoked or loses a right, so do the devices that it let in, and those that they let in. An invitation that it made before is checked again when it is used.

What uses folders, a terminal or environment variables of the person at the Space's machine is only done there, such as `--pass-env`.

The daemon stays up while a device is paired. For as long as one is paired or invited, it also answers at UDP port 7345 on every address of this machine. Whoever connects there has to prove a key that the Space knows, or can do nothing but use an invitation. `listen` narrows that to one address, and with `--offline` only what `listen` names is open.

A device connects directly where that works, also through most home routers once both are at a [relay](../relay.md). It goes to a relay only if the Space names one. Then one `sei` at a time on each device uses it for that Space: a second one that runs meanwhile looks on the local network and Tailscale only, and says so if it finds nothing.

Everything else listens on this machine only. To answer devices at one address only, write in `config.toml`:

```toml
listen = "192.168.1.20:7345" # one private address of this machine; public ones are refused
```

An application of your own can be a paired device too, with the [client libraries](../sdk/quickstart.md).

### Moving, copying and recovering a Space

Run these on the machine itself, with the Space stopped (`sei daemon stop`). Paired devices cannot run them. Which one to use is explained in [Restoring or copying a Space](../guide/security.md#restoring-or-copying-a-space).

| Command | Description |
|---|---|
| `sei --home <empty-dir> space receive [--cancel]` | On the machine a Space goes to: print a text that names this directory. Nothing starts there until the Space has arrived. `--cancel` gives up and prints a text with which the Space goes on where it was |
| `sei space export <file> --move-to <text>` | Stop this Space here and write it to an encrypted file that only that directory can open. Compare the number both machines show. If the file is lost, run it again with another file name |
| `sei space export <file> --clone-to <text>` | Write a copy of the history only. This Space goes on |
| `sei space export <file>` | Write a backup. The file alone never lets anybody go on with the Space. It is a copy of its own: a later purge does not reach it. [What a backup cannot protect you from](../guide/security.md#restoring-or-copying-a-space) |
| `sei space import <file> [--records <dir>]` | Open the file. It is checked as a whole before anything in it can be seen. After a move it prints a text for the machine the Space came from; run it again to see that text again. A backup also needs `--records` |
| `sei space complete <text>` | On the machine the Space left: end the move with the text from the other one |
| `sei space recovery-code` | Print a new recovery code, once. Earlier ones end. Keep it away from this machine |
| `sei space recover --old-host-is-off` | Go on under new keys, with the recovery code. Every device has to be paired again. Everything is [stopped](#emergency-stop) until you release it |
| `sei agents --copied [--json]` | List the Sessions in copied history. `sei logs` and `sei diary read` read them by their full IDs |

`export`, `import` and `recover` ask for the passphrase or code, or read it from the first line of stdin. A Space that left, and a copy, can still be read, and devices can still be revoked there. Everything else exits with `5`.

A file holds the history with its attachments, and the records of what was purged and revoked. It does not hold keys, credentials, `config.toml`, approvals of repository files, or the folders of projects and workspaces. Put those folders at the same paths on the new machine. Until they are there, their Sessions can be read but not continued, and snapshots cannot be restored.

## Projects

A new Space already has its built-in coordinator, `@sei`. Adding a project also creates that project's own coordinator, which uses no process until it has work.

| Command | Description |
|---|---|
| `sei project add <path>` | Register a repository, a subfolder of one, or a plain folder, and create its Project Coordinator. Running it again for a registered source reports the existing project. |
| `sei project add <path> --goal "<text>" [--harness <name> [--model <model>] [--effort <effort>]]` | The same, and send your goal to its coordinator, which then suggests what to begin with. Nothing starts before you approve it. The coordinator needs something to run on: what you name here, or else what `@sei` runs on. If there is neither, nothing is added. Without `--goal`, no model is asked anything |
| `sei project inspect <project-id>` | Show each repository file that can run code or extend an agent (`sei.json`, `.sei/`, `.mcp.json`, `.claude/`, `.cursor/mcp.json`), what it would enable, and whether you have approved it |
| `sei project apply <project-id> [--repo <name>] [--line <branch>] [--commit <commit>] [--json]` | Show what Tasks delivered to a branch and yours does not have yet. With `--commit`, and the commit that you were shown, bring your branch there. The project's folder has to be on that branch, the step a plain fast-forward, and no Session at work in the folder. Files with changes of yours that it would touch make Sei refuse |
| `sei project remove <project-id>` | Remove a project and archive its coordinator. Its history stays. Archive the project's workspaces first; a running agent blocks removal |
| `sei project pause <project-id>` | Stop everything that runs in the project, on every machine, and start nothing there until you resume it. You can still talk with its coordinator. It says what it stopped, and anything of which it cannot be sure |
| `sei project resume <project-id>` | Let a paused project go on. It first shows what was stopped. Work that was stopped is not started again by itself |
| `sei project archive <project-id>` | Pause the project, archive its coordinator and end the standing permissions for it. Folders, branches and history stay. `sei project restore` brings it back, still paused |
| `sei project restore <project-id>` | Bring back a removed project and its coordinator under the same IDs. Adding a removed project's folder again points you here |
| `sei project list [--json]` | Show the projects, with their IDs and folders |
| `sei project adopt <session> --into <project-id> \| --new "<name>"` | Give a Session that [belongs to no project](#work-without-a-project) one |
| `sei project settings <project-id> [--name <text>] [--harness <name> [--model <model>] [--effort <effort>] \| --any-harness] [--after-limit on\|off] [--quiet on\|off] [--follow-pulls on\|off] [--add-repo <path> \| --drop-repo <name>] [--instructions <file> \| --no-instructions]` | Show or set [how a project works](#how-a-project-works) |
| `sei project context <project-id> [--history] [--json]` | Show what there is to know about a project: your instructions, the notes with who made them and from what, which Tasks have them, and what was found out and delivered. With `--history`, also the notes that do not count any more, and why |
| `sei project files list <project-id> [--all] [--json]` | List the [files that you keep with the project](../guide/feed-and-tasks.md#keep-files-with-a-project), and what its Tasks delivered. With `--all`, also the earlier versions and what was taken out |
| `sei project files add <project-id> <path>... [--to <folder>]` | Keep files, or all that is in a folder, as they are now. A file that changed gets a new version |
| `sei project files save <project-id> <file>[@<version>] [--to <path>]` | Write a version, or a folder of the library, to this machine. Nothing that is there already is written over |
| `sei project files remove <project-id> <file>[@<version>]` | Take out one version or all of them. Tasks that work from it wait until you choose something else |
| `sei project files erase <project-id> <file>[@<version>] [--allow \| --grant <permission-id>]` | Remove what a file says for good, also from the Sessions that opened it. The steps are those of `sei diary erase-event` |
| `sei project env <project-id> [--allow <NAME>]... [--clear]` | Show or set which variables this project's harnesses may receive. Values come from the environment the daemon started in, never from the request, and stay in the daemon's memory: repository hooks, git and other child processes start without them. `SEI_` names are reserved |
| `sei project outbound <project-id> [--allow <PERMISSION>]... [--clear]` | Show or set what this project's harnesses may do with the [credentials that Sei keeps](#credentials-that-sei-keeps): `llm:<credential>:<model>` to ask that model, `svc:<credential>:/<path>` to read exactly that path, `git:<credential>:fetch`, or `git:<credential>:push:refs/heads/<branch>`. There is no wildcard. Taking a permission away also ends a request under way |
| `sei project results <project-id> [--share on\|off] [--read on\|off]` | Show or set whether Tasks and Goals made from now on [share what they find](../guide/feed-and-tasks.md#share-results-across-tasks), and whether this project's agents may look for that. Both are off at first. `--share off` also hides at once what was shared before |
| `sei results list <project-id> [--json]` | List every version of what the project's Tasks handed in, newest first, and whether others can see it |
| `sei results verify <result>`, `sei results reject <result>` | Confirm the newest version of a result, or hide it in all versions |

Repository configuration stays disabled until you approve its exact content on this machine. Any change to those files, or to the project's identity, needs a new approval. Sei records approvals in your Space directory and never writes them into the repository.

### How a project works

`sei project settings <project-id>` shows what is set, and what the project's coordinator runs on. What you change counts for work that begins after that; what runs, and what was chosen for one piece of work, stays as it is.

- **Harness, model and effort** are for new Sessions and the first run of a Task where nobody names something else. Another harness or model that you name gets nothing of what was chosen for the usual one. The coordinator itself is set with `sei bot set`.
- **`--after-limit off`** has each run that a usage limit stopped ask you before it goes on. Otherwise it goes on by itself once the limit is over.
- **`--quiet on`** gives no notice of what is merely done. Whatever waits for you still gives one, and all of it stays in the Feed.
- **`--follow-pulls on`** has agents go on by themselves with [the pull requests that they open](../guide/feed-and-tasks.md#pull-requests-that-agents-open), in Tasks that open one from then on. `sei tasks follow` says so for one Task.
- **`--add-repo <path>`** adds another Git repository on this machine to the project. It goes by the name of its folder, and [Tasks can work in it](../guide/feed-and-tasks.md#work-in-several-repositories). `--drop-repo <name>` takes it out again: no new Task can name it, and what works there goes on.
- **`--instructions <file>`** says to everybody who works in the project what that file has now, up to 16 KiB: its coordinator, its Tasks and their Sessions. Sei does not read the file again, so give it once more after you change it. Who works already is told before they go on. Do not put a key in it.

The effort is how much the model is to think, in the harness's own words, such as `low` or `high`. `sei exec`, `sei resume`, `sei tasks run`, `sei session switch` and `sei bot set` take it as well. Codex, Claude Code and Pi can be told; other harnesses refuse it. Where the model does not take what you ask for, nothing is sent, and Sei says so. It never uses another effort in its place.

A command that an agent runs cannot change `sei project settings`, `sei project env`, `sei project outbound` or `sei project results`, and cannot judge results. Sei recognizes it by the variables that harnesses set, so a program that removes them could.

#### Work Without a Project

`sei exec "<prompt>"` with neither `--project` nor `--workspace` starts a Session that belongs to no project. It works in an empty folder of its own. Such work is in `sei agents` and in your history, and `@sei` is in charge of it.

If it turns into something, `sei project adopt <session> --new "<name>"` makes its folder a project of that name, and `--into <project-id>` moves it into one that you have. Nothing is copied. The Session keeps its ID, its history and its folder, and the project's coordinator is in charge from then on. The Session has to be at rest. What has a project once cannot move to another one, so that nothing from one project gets into another.

### Credentials that Sei keeps

With `--pass-env`, a harness holds the key itself. Instead, name the key in `config.toml` in the Space directory, and only the daemon ever has it:

```toml
[[credentials]]
name = "work"
kind = "llm"
harness = "codex"                          # or "claude", "pi", "opencode" or "plugin/<name>"
url = "https://api.openai.com/v1"          # Claude Code: https://api.anthropic.com
auth = "env://OPENAI_API_KEY"              # Claude Code also needs: header = "x-api-key"

[[credentials]]
name = "tickets"
kind = "service"
url = "https://tickets.example.com/api"
auth = "op://Work/tickets/token"

[[credentials]]
name = "github"
kind = "git"
url = "https://github.com"
auth = "keychain://github-token/me"
```

For Pi, OpenCode and one from a plugin, add `api = "messages"` or `api = "responses"`: which of the two model interfaces is at `url`. A harness can have several credentials: [the next one is used when one is at its limit](#when-an-account-is-at-its-limit).

`auth` says where the key is kept: `env://NAME` for the environment the daemon starts in, `op://vault/item/field` for the 1Password CLI, or `keychain://service/account` for the system's keyring. Sei refuses a `config.toml` that holds the key itself. It is sent as a bearer token unless `header` names another header. Restart the daemon after a change, then allow each project what it needs:

```sh
sei project outbound <project-id> --allow llm:work:gpt-5.4 --allow "svc:tickets:/open?page=1"
```

The harness asks its model through Sei, with a permission that works only while one of the Session's turns runs. Sei checks each request, and again twice a second while it is answered. Anything else gets `SCOPE_FORBIDDEN` and is not sent. Sei also refuses addresses on this machine or a private network and answers that lead elsewhere, with `SSRF_BLOCKED`. If an answer repeats the key, Sei overwrites it.

- Without a model credential, or with only one that has `fallback = true`, a harness uses its own login as before, and its own screen (`sei attach --ui tui`) always does. Pi and OpenCode use one only in a [sandbox](#sandboxes).
- Use of a model credential counts towards `api_usd_per_day`, because no plan pays for it.
- Commands find a service in `SEI_SVC_<NAME>_URL` and send `SEI_SVC_<NAME>_LEASE` as the bearer token. Codex and Claude Code run commands in their own sandboxes, which usually have no network, so a command may not reach it.
- The same limit holds for the Git address below.
- Harnesses run as your user. This keeps a key out of their environment, files and history. It does not stop a program that can read your other files or talk to your keyring.

A `service` can also need a token that lasts only for a while, or a signature on each request:

```toml
[[credentials]]
name = "builds"
kind = "service"
url = "https://builds.example.com/api"
auth = "op://Work/builds/refresh-token"
app = "op://Work/builds/client-secret"     # only if the client has one beside the refresh token

[credentials.oauth]
url = "https://login.example.com/token"    # Sei gets tokens here, and nowhere else
client = "my-client-id"
grant = "refresh_token"                    # or "client_credentials": then auth is the client secret
scope = "builds:write"

[[credentials]]
name = "codebuild"
kind = "service"
url = "https://codebuild.eu-west-1.amazonaws.com"
auth = "op://Work/aws/secret-access-key"   # signs each request, and is never sent

[credentials.aws]
key = "AKIA…"                              # the ID of the access key
region = "eu-west-1"
service = "codebuild"
```

- **Tokens:** Sei gets a new one shortly before the old one ends. If the login service refuses, or gives a token that is good for more than `scope` says, nothing is sent to the service itself. Sei names itself with HTTP Basic, as OAuth 2.0 wants it.
- **A refresh token that works only once** cannot be used, because Sei does not store the next one. Use `client_credentials` there.
- **AWS:** only [requests of plugins](#requests-of-plugins-to-a-service) are signed, each as it leaves. S3 and temporary keys do not work.

#### Where work that starts by itself may go

When you let a Bot start work without asking, you allow each harness and model together with where it sends what it is told: the address, the account, and the region and retention if you wrote them down. Sei looks at this again each time, once the harness runs and before anything is said to it. If one of them is another one, or cannot be told, nothing is sent and you get a card. Run the Task yourself, and it goes there; allow it again, and it may from then on.

- **It has to have run there once.** Until something ran on a harness, Sei does not know where it sends your code, so you cannot allow it yet.
- **Sei cannot see the region or how long a vendor keeps what it gets.** For a model credential you can say it with `region = "eu"` and `retention = "30 days"`. Any text will do, and a change to it counts as another place. With a harness's own login there is no place to say it, so Sei only notes that nobody did.
- **Another key does not stand in** when an account is at its limit, unless you allowed that one as well.
- **After an upgrade** from a version that did not note this, Sei asks you again about what Bots may start by themselves.

#### When an account is at its limit

A rate limit is over soon. A plan or a balance that is used up is not, and to ask again does not help. Sei tells the two apart, also when a gateway packs the answer into an error of its own.

A harness that uses a credential goes on with the next one by itself, before anything of the answer has arrived. That is only a credential for the same harness, at the same `url`, that the project may use for the same model. Sei never changes the model or where your code is sent. If the limit is over within a minute, nothing changes, because another account would have to read the whole conversation again. The next turn starts with the first credential again once it works.

Your own login comes first where a project has no credential. To let one stand in while the login is at its limit, add `fallback = true` to it and allow it for the project. It costs money that the plan would not have cost, so without this line it never happens:

```toml
[[credentials]]
name = "spare"
kind = "llm"
harness = "codex"
url = "https://api.openai.com/v1"
auth = "env://OPENAI_API_KEY"
fallback = true

[accounts]
keep_percent = 20
```

- If no account can go on, the run of a Task rests until the limit is over. All that starts by itself waits too. After that, one goes on in the first minute, two more in the second, four more in the third, and so on. Each one is checked again before it starts: an emergency stop, a pause, a withdrawn approval or a budget still holds it back.
- What you start yourself is always tried.
- When the service does not say when a plan or balance works again, nothing is tried again. `sei feed` shows it once, however many runs wait for it.
- `keep_percent` of a plan's allowance stay for you: Tasks that start by themselves wait once only that much is left. `0` turns this off. Only Codex and Claude Code say how much is used.

| Command | What it does |
| :--- | :--- |
| `sei account list [--json]` | Show each login and credential, what it cost in the last 24 hours, how much of a plan is used, and until when one is at its limit |
| `sei account rotate <harness>` | Ask the next account first from now on. A turn that runs keeps its own |
| `sei account reopen <harness> [<credential>]` | Say that an account works again, for example after you paid. What waited goes on in small groups |

The history of a Session says which account paid from when on, by the name of the credential.

#### Fetch and push with a login that Sei keeps

Git in the harness's environment then goes through Sei for that host, for `https://` addresses and the usual SSH ones. Neither your Git settings nor the repository's change, and Git gets no other login and no SSH. Only the project's own repository can be reached.

- **What a push may do:** move or create one branch or tag, without dropping a commit that is there. Sei refuses deletions, forced pushes, several refs at once and push options. It judges by the commits in the Session's folder, so fetch first.
- **A push that the project's list does not allow** opens a gate that shows the commit, the ref and the address. `sei gate approve <gate-id>` allows exactly that, once, to the Session that asked. The harness then pushes again.
- **A lost answer:** Sei never sends a push twice. It looks up where the branch is, also after a crash. If that does not tell, the same push is refused until this is settled.

| Command | What it does |
|---------|--------------|
| `sei outbound list` | Show the pushes, and the requests of plugins, that are not settled |
| `sei outbound settle <operation-id> --arrived\|--failed` | Look at the host once more, and if that does not tell, take your word for it. An agent cannot do this |

A link inside one of those files may point elsewhere in the project. Sei refuses to review a link that leads outside the project, a special file such as a pipe, or files too large to review. Hooks and services run from the exact content you approved; approving never runs anything by itself.

## Workspaces

| Command | Description |
|---|---|
| `sei workspace new <project-id> [--title "..."] [--checkout local\|worktree\|sandbox\|dir\|task_folder] [--base <ref>] [--repo <project-id>]... [--worker <name>]` | Work in the project folder itself (`local`, the default), in a plain folder (`dir`), on a new branch in a separate worktree (`worktree`), in a sealed-off copy (`sandbox`, see [Sandboxes](#sandboxes)), or across several repositories at once (`task_folder`, one `--repo` per repository). A new worktree or sandbox starts from the committed state of `--base` and never carries your uncommitted changes. If any repository in a task folder fails, the ones already made are removed. `--worker` has what works in a sandbox run on [another machine](../multi-machine/overview.md#running-work-there). |
| `sei workspace sandbox <workspace-id>` | Try out whether the sandbox holds on this machine, then show what it can read, write and reach |
| `sei workspace approve-hooks <workspace-id>` | Show the repository files that would run and what they enable, then ask you to approve them |
| `sei workspace settle <workspace-id>` | Run the settle hooks and stop services marked to stop on settle |
| `sei workspace archive <workspace-id> [--force] [--reason "..."]` | Archive the workspace and, when safe, delete the worktree Sei created for it |

When the repository's configuration is approved, a new worktree also gets the paths `sei.json` lists under `worktree`. Each `sharedPaths` entry becomes a link to the same file or directory in your project folder, so edits are shared. Each file named in `copyInclude`, such as `.worktreeinclude`, lists one path per line to copy privately into the worktree; blank lines, `#` comments, globs and `!` lines are skipped. Only entries that exist, are ignored by Git and stay inside your project are used, nothing already in the worktree is replaced, and copies stop at 50,000 entries or 2 GiB. The contents of those include files are part of what you approve, so a later edit to them needs approval again. A service's `previewUrl` is offered for opening only when it is `http` or `https` on `localhost`, `127.0.0.1` or `[::1]`.

Services and background hooks run until the workspace settles or is archived, or the daemon stops. If the daemon is killed instead, they are stopped within a few seconds, even when the command that started them has already exited. Whatever a foreground hook leaves running ends with that hook; mark a hook as `background` to keep it. A process that moves itself to a new session is outside Sei's reach.

Archiving never deletes your own folder, even with `--force`. A worktree Sei created is deleted only when no other workspace uses it, an agent or task worked in it, and it holds nothing unsaved. If it has uncommitted files or commits that exist nowhere else, also in another worktree of the repository inside it, archiving stops and lists them; `--force` deletes anyway after you have reviewed that list. Files that Git ignores are not listed, nor is a separate clone in an ignored directory. A worktree whose origin Sei cannot confirm is kept on disk and listed for you to handle. Every cleanup records who asked for it and why.

### Sandboxes

```sh
sei project outbound <project-id> --allow llm:work:gpt-5.4
sei workspace new <project-id> --checkout sandbox
sei exec --workspace <workspace-id> "Update the dependencies and run the tests"
```

A sandbox is a copy of the repository with its own Git data and its own home folder. The operating system keeps everything that runs in it inside: the harness, its commands, `--verify` checks, hooks, terminals, and Git when Sei looks at the files.

- **It can** change its copy, its home and its temporary folder, and read the system's programs and your repository's history.
- **It cannot** read your other files, logins, keychain or this Space, see other programs, or change your repository.
- **On Windows,** it reaches neither the drives of Windows nor its programs.
- **On Linux,** it runs only programs made for the machine's own 64-bit processor.
- **Its network** is only what `sei project outbound` lists for the project, through Sei, and only while a turn runs. Package registries are not reachable, so install steps that download something fail.
- **It needs a model credential in Sei.** Your own Codex or Claude Code login is never available inside, so without a credential the turn does not start. `--pass-env` is refused for the same reason.
- **Codex, Claude Code, Pi and OpenCode** can run in it. Pi and OpenCode then use their own tools, also in the background and without asking, because the sandbox is what limits them. Both need `--model`, and Sei stops the turn if OpenCode picks another model. OpenCode runs nowhere else, and needs version 1.19.6 or newer. Codex refuses some commands by itself, such as `rm -f`.
- **Left out:** `sharedPaths`, `copyInclude`, services, a harness's own screen, and forks that copy the code. Files in Git LFS and submodules are not fetched.

Compilers and package caches in your home folder are not visible either. Name the folders that sandboxes may read in `config.toml`, then restart the daemon:

```toml
[sandbox]
read = ["~/.rustup/toolchains/stable-aarch64-apple-darwin", "~/.cargo/registry"]
```

Commands in the `bin` folder of each are found by name. Nothing in a sandbox can change these folders. Sei refuses your whole home folder, this Space, and folders where logins are usually kept, such as `~/.ssh` or all of `~/.cargo`. It does not look through the rest, so name only folders without secrets. A sandbox has its own home, so a tool that looks for its cache there needs a link first, such as `mkdir -p ~/.cargo && ln -s /Users/me/.cargo/registry ~/.cargo/registry` before `cargo test --offline`.

A workspace stays a sandbox for as long as it exists. If this machine cannot isolate it, Sei refuses to create it or to run anything in it, and never falls back to running without a sandbox. macOS has what it needs. Linux needs `bubblewrap` at `/usr/bin/bwrap` and user namespaces. Ubuntu 23.10 and later block those for `bwrap` until AppArmor allows it.

Commits stay in the sandbox. To take them over, fetch from the `root_path` that `sei workspace new` printed, with Git 2.45.1 or newer, and review them first. Do not run Git or open an editor inside that folder yourself: its settings can name programs, and those would run as you.

A sandbox limits what a program can reach. It does not limit how much disk space it uses, and it does not protect against a flaw in the operating system.

## Terminals

A terminal belongs to a workspace and runs your login shell in its folder. It is a tool beside the conversation: Sei stores none of what it shows, and it never counts as proof that a task is done.

| Command | Description |
|---|---|
| `sei terminal open <workspace-id> [--name "..."] [--keep] [--detach]` | Open a terminal and use it here. `Ctrl+]` leaves it running. `--detach` only opens it and prints its ID. `--keep` keeps it when the workspace is settled |
| `sei terminal list [--json]` | List open terminals |
| `sei terminal attach <terminal-id>` | Use an open terminal. You see what it shows now, even if you were away or your connection could not keep up |
| `sei terminal close <terminal-id>` | End a terminal and everything that runs in it |
| `sei attach <session-id\|name> --ui tui [--pass-env <NAME>]` | Open Codex's or Claude Code's own screen on a copy of the Session's conversation. The Session itself stays as it was, and Sei records nothing of what is said on that screen. Not while a turn runs, not for Pi, and only on the Space's own machine |

Terminals stay open when you leave, when Sei is upgraded, and for a minute after the daemon fails, which is long enough for your next command to pick them up. An open terminal keeps the daemon running. Settling the workspace, archiving it and `sei daemon stop` close them. A program that moves itself to a new session is outside Sei's reach. If a connection ends while you type, the last keys may not have arrived: attach again and look before you repeat them.

A shell gets none of your credentials from Sei. It is not sandboxed: it can do what you can do on that machine.

## Checkpoints

| Command | Description |
|---|---|
| `sei checkpoint list <workspace-id>` | The workspace's snapshots, oldest first: a baseline before an agent's first turn there, one after each turn, the ones you take, and the protection snapshot taken before each rollback |
| `sei checkpoint create <workspace-id> [--agent <session-id>] [--note "..."]` | Take a snapshot now, with an optional note. It joins the series of the Session that last worked there unless you name one |
| `sei checkpoint diff <from-id> [to-id]` | The files that differ between two snapshots of a workspace, with added and removed line counts. Without `to-id`, compares with the files as they are now; this reads only and records nothing |
| `sei checkpoint rollback <checkpoint-id>` | Put the code back as it was at that snapshot. If the files changed outside Sei since its last snapshot, they stay as they are and the code goes into a separate directory |

A snapshot covers tracked and untracked files and leaves out ignored ones. Each one records its Git ref, the commit it was taken on, and how many files and lines changed since the snapshot before it. Taking one never changes your staging area, branch, commits or `git status`. A plain folder is snapshotted file by file into the Space's content store, without creating a `.git` folder; a link pointing out of the folder, or a device or socket file, is refused.

Before a rollback, Sei snapshots what is there now. The rollback prints that snapshot's ID, so rolling back to it undoes the rollback. A single repository or folder that is still as Sei last recorded it is restored in place: files added since the snapshot are deleted, changed ones are written back, and ignored files such as `target/` or `node_modules/` stay. Your staging area, branch and commits are not touched. Restoring never runs anything again and cannot undo what already left the machine, such as a push or a sent message.

Sei restores into a new directory under the Space's `restores/` folder instead, and leaves your files as they are, when the workspace spans several repositories, when the files changed outside Sei since the last snapshot, or when there is no earlier snapshot to compare with. If any repository fails, everything made for that attempt is removed and the originals stay as they were. Either way the outcome is recorded on the protection snapshot and on the agent's timeline.

A rollback is refused while any session's turn is running in the same checkout, or while another Git command holds the repository's index lock; a turn cannot start while a rollback is under way.

## Agents

| Command | Description |
|---|---|
| `sei provider list [--check-updates]` | Show where Claude Code, Codex, Pi and OpenCode are on this machine, their versions, whether you are signed in, and why Sei cannot use one if it cannot. A login of Claude Code that has expired and cannot be renewed counts as not signed in. OpenCode is never started to ask, because it runs only in a [sandbox](#sandboxes). `--check-updates` also asks the public npm registry for the newest versions, and looks up the public list of engines that speak the Agent Client Protocol. Sei keeps that list, shows it offline too, and runs only OpenCode of it by itself. Another one can come [from a plugin](#coding-agents-from-a-plugin). `sei exec --harness` with one of them exits `3`, and the engine is not started |
| `sei provider check <name> [--project <project-id>] [--next] [--json]` | Try out what a coding CLI really does, in each way in which Sei starts it: directly on this machine, as a Bot, in a [sandbox](#sandboxes), and on each of your other machines. See [what it has to show](#what-a-coding-cli-has-to-show-first). It also says when nobody is signed in or the login has expired, which these tries cannot show. `--next` tries one [from a plugin](#coding-agents-from-a-plugin) with the newer version of Sei that was [downloaded and waits](#newer-versions). Exits `1` if something is missing |
| `sei provider install <name>...` | Run the vendor's official installer for a CLI that is not here yet; `--top3` does all three. Anything already here is reported and left alone, even if it is broken. The installer decides where the CLI goes and may add that directory to your shell profile |
| `sei provider update <name>` | Update a CLI with its own update command. One from Homebrew is left to `brew upgrade` |
| `sei provider manage <name> [--stop]` | Have Sei keep [a copy of its own](#a-copy-that-sei-keeps) of a CLI for work in sandboxes. What you installed stays as it is. With `--stop`, new conversations begin with that again |
| `sei agents [--json]` | List your delegated Sessions with their status and whether a turn is running now. `pending` means the reply came but a command or subagent it started is still running. Read-only; it never wakes anything |
| `sei usage [--agent <session-id\|name>] [--provider <name>] [--by model\|day\|project\|goal\|task\|purpose] [--project <project-id>] [--since <YYYY-MM-DD>] [--json]` | Show what turns used, by harness and model: tokens with the share read from the cache, estimated cost, and output tokens per second. The figures are the harness's own. What it did not report is shown as unknown, with the number of turns, and never as zero. `--by` sums up the same figures by day in your [time zone](#triggers--diagnostics), by Goal, or by what they were for: turns, private questions, reviews, checks, guesses, or tidying up notes `--by project` shows what a project's Bots used to coordinate apart from what its Sessions used to do the work. A Bot's turn about several projects, or about none, is counted on its own. `--project` and `--since` narrow any of these |
| `sei mcp add <name> --project <project-id>... (--credential <credential> \| [--env <VARIABLE>=<credential>]... -- <command>...)` | Connect a [server of tools](#tools-that-your-agents-share) to projects, or change how it is started. Name it again with all its projects to change them. Another program, address or credential has to be approved anew |
| `sei mcp pins [<server>] [--json]` | Show all that a server says of its tools now, word for word, what is odd about it, and which of them you approved. Without a server, list the servers. This starts the server |
| `sei mcp trust <server> --seen <code> [--tool <name>]...` | Let agents use the tools that `sei mcp pins` just showed. `<code>` is what it ended with, so nothing else is approved. Without `--tool`, that is every tool that nothing serious was found in; the others are refused |
| `sei mcp remove <server>` | Stop a server and forget what was approved of it. The folder that it ran in stays |

### What a coding CLI has to show first

A coding CLI gets work only after Sei saw it do all that it has to, the way it is now. Sei plays the model for that, so it costs nothing, and none of your files are used. The hooks that you set for Claude Code and Codex, and the program that Codex notifies, do not run then. The CLI does keep these short conversations in its own history, under a folder called `trial` or `check`. It has to do what the model wants, stay where it works, ask first or take a no, go on with a conversation after it was closed, stop when it is told to, and admit a failure. A Bot must also have no tools but Sei's.

- **Each way counts by itself.** What it does in a [sandbox](#sandboxes) says nothing about what it does without one, as a Bot, or on another machine. Its own screen, `sei attach <session-id> --ui tui`, counts as without one.
- **Claude Code, Codex, Pi and OpenCode** are tried by themselves before their first turn of that kind, so that turn starts later. One [from a plugin](#coding-agents-from-a-plugin) waits until you run `sei provider check`, also before [a newer version of Sei](#how-a-new-version-takes-over) takes over by itself.
- **Only as it was tried:** it is tried again after its program was replaced, also by the same version, and after a change to its settings, its login, how it is paid for, or Sei itself.
- **If something is missing,** it gets no work that way, and you read what. Your Sessions stay as they were. Once that is repaired, run `sei provider check <name>`.

### A copy that Sei keeps

`sei provider manage codex` has Sei keep a copy of Codex of its own, beside the one that you installed. It does nothing to yours: only `sei provider update` updates that, and only when you say so. This is for Claude Code, Codex and Pi, and only if those who release Sei signed a version of it for your kind of computer. Otherwise the command says so, and what you installed is used as before.

- **Only in [sandboxes](#sandboxes) on this machine.** What runs there can read the copy and cannot change it, not even by moving its folder away. Without a sandbox nothing could prevent that, so a turn without one, a Bot, and another machine go on with what is installed there.
- **Nothing of it is installed.** Sei compares what it downloads with what was signed, unpacks it into its own folder, and runs no script that comes with it.
- **It is tried first,** as [any coding CLI](#what-a-coding-cli-has-to-show-first) is. One that lacks something is removed again, and work goes on with the one before. `sei provider list` says under `kept` what it lacked.
- **New versions** come as you chose [for Sei itself](#newer-versions). With `auto` they come by themselves. With `remind`, run `sei provider manage codex` again to get one.
- **A conversation stays with the copy that it began with.** A newer one takes it over only after Sei saw it go on with a conversation of that older one. Until then Sei keeps both. A conversation that began with what you installed goes on with that.
- **If something changes the copy,** Sei does not use it again. It puts that one aside for you to look at, says so in `sei daemon status`, and gets it anew.
- **If a copy is withdrawn,** no turn begins with it. A conversation that no other copy was seen to go on with stops there. You can still read it, and begin a new one.

### What a turn may do without asking

Claude Code and Codex edit files in the workspace and run commands in their own sandboxes without asking. In `sei exec` and `sei -p` nobody can answer, so a turn that needs more ends there with exit code `3`.

A command that tries to reach the network there fails to connect, and the turn goes on. That includes what your shell's startup files do, such as reading a password from a vault. Your own settings of Claude Code and Codex can open the network for commands.

Claude Code also asks about a command that it cannot read beforehand, such as one with a variable. Sei allows it, because Claude Code's sandbox holds it like any other. Sei does not do that when your own Claude Code settings make the sandbox leave a gap: with `excludedCommands` or `enabledPlatforms`, or with `ask` or `deny` rules for commands, which such a command could slip past. The turn then ends as above.

### Tools that your agents share

Agents of a project can use tools from servers that speak the Model Context Protocol (MCP), such as an issue tracker. First name the server's login in `config.toml`, as [another credential that Sei keeps](#credentials-that-sei-keeps):

```toml
[[credentials]]
name = "tracker"
kind = "mcp"
auth = "op://Work/tracker/token"
url = "https://tracker.example.com/mcp"    # Only for a server on the web
```

Restart the daemon. Then connect the server, look at what it has, and approve it:

```sh
sei mcp add tracker --project <project-id> --credential tracker
# or a program on this machine, which gets its login in a variable:
sei mcp add tracker --project <project-id> --env TRACKER_TOKEN=tracker -- npx -y @example/tracker-mcp

sei mcp pins tracker
sei mcp trust tracker --seen <code>
```

- **Who can use them:** Codex, Claude Code and the other harnesses, in Sessions of these projects, also in a sandbox or on another machine. A Session uses them through one tool of Sei, so a server that you add later is there at once. Bots cannot use them, and neither can work that has something in it that somebody outside wrote.
- **What an agent reads:** only descriptions that you approved. An answer is marked as data from outside, with the tool and the start of the digest you approved. Secrets that Sei knows are taken out of it, and it is cut after 64 KB. It is kept only in the history of the Session that asked, so a purge of that Session removes it.
- **When a tool changes:** Sei looks when the server says so, when it starts, and before a use if the last look is a minute old. A tool that says anything else than you approved, or is new, is held back at once. You get a card, and `sei mcp pins` shows both wordings. The other tools go on.
- **One server for all:** the agents of a project share one process, which stops after ten minutes without use. Another project has its own. Agents never get the login. The emergency stop ends the servers too.
- **What Sei does not do:** it does not sign in to a server for you in a browser, and it does not run the program in a sandbox. The program runs as your user, in `mcp/<name>` in the Space directory, with the variables that you name and none of your others. Connect only programs that you would run yourself.
- **If an answer is lost,** for example because the daemon was restarted, the agent is told that nobody knows whether the tool did its work. Sei does not ask again.

### Plugins

A plugin is a program that somebody else made for Sei. It comes as one file, and it gets nothing in a project that you did not see and approve first. [How to write one](../plugins/write.md)

```sh
sei plugin inspect example-ci-1.0.0.sei-plugin                         # what is in it and what it asks for; runs nothing
sei plugin install example-ci-1.0.0.sei-plugin --project <project-id>  # what it would get here, and what is different from before
sei plugin install example-ci-1.0.0.sei-plugin --project <project-id> --approve <digest> --publisher <key>
sei plugin bind <plugin-id> ci.check                           # the project gets `ci.check` from this plugin
```

| Command | Description |
|---|---|
| `sei plugin list [--project <project-id>] [--json]` | Show the plugins with what each may do, and all that you decided about them |
| `sei plugin bind <plugin-id> <capability> [--instead]` | Have the project get a capability from this plugin. Two plugins may offer the same one, and only you choose. `--instead` replaces the choice you made before |
| `sei plugin unbind <capability> --project <project-id>` | Have the project get it from no plugin |
| `sei plugin call <capability> --project <project-id> [--input <json>]` | Ask for it yourself and print the answer |
| `sei plugin calls --project <project-id> [--json]` | Show who asked which plugin for what, and how it ended. What was asked and answered is not kept there |
| `sei plugin install <file> --project <project-id> --refuse <digest>` | Remember that you do not want this package |
| `sei plugin remove <plugin-id>` | Take it out of the project. What it does right now ends before this command does, also a turn of a harness that comes from it. The same happens to the old version when you approve a package that replaces it. If something of it does not end in time, the command says so and exits with `1`; the plugin is removed, replaced or refused all the same |

- **What it can reach:** each call starts its program anew in a [sandbox](#sandboxes) of its own, and the program is gone when the call ends. It sees its own files, and the files of the project only if you approved that, both read-only. It has no network, no login, none of your variables, and it cannot start other programs. It gets what other plugins offer only through Sei, and only if its package says so.
- **Who can use it:** agents in Sessions of the project find what you chose in the same tool as [the tools they share](#tools-that-your-agents-share), as `plugin/<capability>`. An agent that may only read cannot reach a capability that changes something, not even through another plugin.
- **When it ends early:** a call takes 5 minutes at the longest. It ends at once when nobody waits for the answer any more, when you stop the Session, remove the plugin or use the [emergency stop](#emergency-stop). If the daemon goes down during a call, the call is noted as `unknown` and is not made again.

#### New versions of a plugin

A new version is a new package, so `sei plugin install` shows what is different and asks you again. For a signed plugin you can leave that to Sei:

```sh
sei plugin trust <plugin-id>                                       # its later versions may take its place; --end takes this back
sei plugin install example-ci-1.1.0.sei-plugin --project <project-id> --update
sei plugin refuse <digest> --project <project-id>                  # this version never runs again
```

- **What `--update` puts in place:** a later version by the same author from the same source, that asks for nothing more than you approved and still has all that you chose from it. Anything else is refused, and you look at it as before. A version that you already decided about is never put in place this way. An older one neither.
- **Tried first:** Sei starts the new version alone before it takes the place of the old one. If it gives no answer, the old one stays.
- **What goes on right now** ends with the version that it began with.
- **Work that waits** goes on with the new version. If that says that it cannot read what the old one kept, the old one brings this work to its end, and you turn the workflow on again for new work.

#### What a plugin keeps for itself

A plugin can keep something from one call to the next, such as how far it read a list. Its package has to say so, and you approve that with the rest. No other plugin and no other project can read it.

```sh
sei plugin kept --project <project-id>              # who keeps how much, also of plugins that you removed
sei plugin restore <plugin-id> --from <former-id>   # give it back after you installed the plugin again
sei plugin clear <plugin-id>                        # delete it for good
```

- **After you remove a plugin,** what it kept is set aside, and nothing can read it. Sei never deletes it by itself.
- **After you install it again,** it starts with nothing, and `install` tells you what is there from before. You decide whether it gets that back. That works only in the same project, and only for a signed plugin by the same author from the same source, in a version that can read it. What you allowed before does not come back with it.
- **`clear`** deletes nothing else: Tasks, requests that nobody knows the end of, and what you decided all stay.

#### What a plugin shows

A plugin can have panels: something to read, and buttons that have the plugin do what it offers.

```sh
sei plugin panel                                     # which panels there are
sei plugin panel <plugin-id> ci.board                # open one; each button has an ID
sei plugin press <button-id> --fields '{"branch": "main"}'
```

- **A button works once,** within 10 minutes, and only on the device where you opened the panel. If what it is about has changed since, nothing is done, and you open the panel again.
- **It approves nothing.** What needs your approval still asks for it.
- **From a paired device** you need access to the whole Space. Without a connection nothing is pressed, and nothing is sent later.
- **If your Sei is older** than a part of the panel, you see its summary only.

#### Work that a plugin carries on

A plugin can also look after something for days, such as a failed check in CI. It is asked for one step at a time, and Sei does what the step says: wait for an event, have an agent do something, or end. Nothing of the plugin runs while it waits, and it goes on after a restart.

```sh
sei plugin on <plugin-id> ci.triage --channel <channel-id> --event check_run.completed --match check_run.conclusion=failure
sei plugin flows --project <project-id>                        # what goes on, and what each waits for
sei plugin off <rule-id>
```

- **What begins it:** only events of a [channel](#events) of the same project, and only what the people did whom `--allow` names there. For everybody else it stays a suggested Task. However often something is told, there is one piece of work for it.
- **Its Tasks:** there is at most one for each piece of work. It waits as a suggestion with its whole text until you approve it. With `--start` it starts by itself, always in a sandbox, and you still decide about what it delivers.
- **Going on:** the plugin can have the same Task go on, also with another harness. Sei first makes sure that this one can take it. If not, the Task stays where it was and the plugin is told why. Pi and OpenCode need a model that you choose, so a plugin cannot change to them.
- **Limits:** a Task that has run 10 times does not go on by itself. Neither does work that took 200 steps, or whose steps failed again and again. You get a [card](#what-waits-for-you) then, to try again or to end it.
- **Have a Bot try it:** `sei bot policy set <bot> --project <project-id> --allow-plugin-retry` lets a Bot have paused work of this project tried again without asking you. It is tried once and at once. If that fails too, the work is yours: no Bot can have it tried again until a step of it succeeded. Work that was paused while no step of it was due stays with you. A Bot sees which work is paused, but not why, because the reason may repeat what somebody wrote outside. It cannot end the work, say what became of a request, or change what a plugin may do. Nothing wakes it for this: it looks when it is awake anyway.

#### Plugins that look at what leaves

You can have a plugin asked before work is delivered, before an agent pushes, before an answer goes to a channel, or before a request of a plugin goes to a service. If it says no, that is not done. Other plugins only look, and are told afterwards.

```sh
sei plugin hook <plugin-id> release.freeze       # from now on this has to agree first
sei plugin hooks --project <project-id>          # who is asked or told, and what is wrong with it
sei plugin unhook <hook-id>
```

- **It says no:** you see the reason, and no approval of yours takes its place. Repair what it found, or end the hook with `unhook`. Nothing is then sent by itself: deliver, push, answer or ask again.
- **It cannot be asked:** that counts as a no. This is so when the plugin was removed, when a new version no longer has the hook, or when it gives no clear answer in 60 seconds.
- **What it cannot do:** change what is sent, or approve something for you.
- **One that only looks** never holds anything up. If it fails, you see that in `sei plugin calls`.

#### Requests of plugins to a service

A plugin has no network. It can only ask Sei to send one of the requests that its package names, with a [credential](#credentials-that-sei-keeps) of yours that it never sees. You allow each of them:

```sh
sei plugin allow <plugin-id> build --credential ci --match branch=main   # only for this branch
sei plugin requests --project <project-id>                               # what you allowed, and what was sent
sei plugin disallow <permission-id>
```

- **Where it can go:** only to the address in the package, and only if that is at or below the `url` of a credential with `kind = "service"`. An answer that leads elsewhere is not followed.
- **What the plugin learns:** only the parts of the answer that its package names.
- **Once:** Sei writes a request down before it sends it, and sends it once. If you take the permission back, remove the plugin, or a hook says no before that, nothing is sent.
- **No answer came:** Sei never sends it again. If the service can show whether it arrived, Sei looks there, also after a restart. If not, you get a card and say what became of it. Until then, nothing more of this kind is sent for the plugin, and the rest goes on.
- **A new version** that sends something else under the same name needs a new `allow`.

#### Coding agents from a plugin

A plugin can also bring a coding agent that Sei does not know. You install that agent yourself. Then:

```sh
sei plugin bind <plugin-id> plugin/acme
sei project outbound <project-id> --allow llm:acme-work:<model>
sei provider check plugin/acme --project <project-id>            # try it out; costs nothing
sei exec --workspace <workspace-id> --harness plugin/acme --model <model> "Fix the login test"
```

- **Its model:** keep a [credential](#credentials-that-sei-keeps) for it, with `harness = "plugin/acme"` and `api`. It has no other way to a model, and always needs `--model`.
- **It has to pass first:** `sei provider check` shows each point of [what it has to show](#what-a-coding-cli-has-to-show-first) with `yes` or `no`. With one `no` it gets no work, and you read why.
- **Only as it was tried:** if its program, the plugin, its credential, or Sei's sandbox changes, it gets no work until you try it out again. Your choice with `bind` stays, and so do its Sessions.
- **Where it works:** only in a [sandbox](#sandboxes) on this machine, not on other machines, and not for a Bot itself.

## Bots

A Bot answers you and suggests work. It has no files, no shell and no network, and does none of the work itself: each Task that it starts runs in a Session of its own, in a new [sandbox](#sandboxes) with a copy of the project. That needs a [model credential that Sei keeps](#credentials-that-sei-keeps); without one the Task is not started, and Sei never runs it outside of a sandbox instead. Every Space has `@sei`, which works in all projects, and one coordinator for each project. Choose what they run on once, such as `sei bot set @sei --harness codex`, before you talk to them. The Bots you create work only in the projects that you name.

Most of what a Bot suggests waits for you as a draft. It starts at once only if you asked for it yourself at a terminal, it is the one single Task that came of your message, and it is in the project that your message names by ID, name, folder or address, or in the only project the Bot has. Sei checks this itself, after the Bot's turn; what the model says about it does not count. From a script, a pipe or a paired device, everything waits for you, except what `sei bot policy` allows, or what you [allowed for a Goal](../guide/feed-and-tasks.md#let-a-bot-begin-what-a-goal-needs).

| Command | Description |
|---|---|
| `sei bot create <name> --specialty "<text>" [--projects <id>,<id>] [--title <text>] [--harness codex\|claude] [--model <model>] [--effort <effort>]` | Create a Bot that answers and suggests only what belongs to its specialty. There is one Bot of each name in a Space, whichever project you create it for. Without a project it only answers |
| `sei bot list [--json]`, `sei bot status <bot> [--json]` | Show Bots with their projects; or one of them, with what it may start by itself there and the suggestions that wait for you |
| `sei bot send <bot> "<message>"` | Say something to a Bot and wait for its answer. Then each Task that came of it is listed as `started` or `suggested`, with its project, what it runs on and how to take it back. Messages wait in line, and [`sei session queue`](#scripting-mcp--acp) works for Bots too |
| `sei bot send <bot> [--project <project> \| --goal <goal-id> \| --no-project] "<message>"` | Say what a message to a specialist [is about](../guide/bots-and-sessions.md#one-bot-for-several-projects). Without it, that is the project that the message names, or else what you last talked about. If it names several, Sei asks you to choose. It works with `--ephemeral` and `--btw` too |
| `sei bot send <bot> --ephemeral ["<question>"]` | Ask it something in private. Neither your question nor the answer becomes a part of its conversation, and Sei does not store them anywhere: not in the history, the search index or a log. It answers from the state of its Tasks, with no tools, so it can change nothing. If you want something done, ask for it without `--ephemeral`, or add it with `sei tasks create`. Without a question you can ask one after the other until Ctrl+D; what was said before is only in the memory of that command. An answer that did not arrive is lost, and Sei never asks again by itself |
| `sei bot panels <bot> [--show\|--allow\|--disallow\|--clear\|--close <panel-id>] [--json]` | List or change the open panels of [an agent somewhere else](#bots-that-run-somewhere-else) |
| `sei tool list <bot> [--json]` | List what [an agent somewhere else](#bots-that-run-somewhere-else) waits for: tools of your applications, and questions |
| `sei tool take <call-id> [--tool <json>]` | Take a call for this machine and print it. No other device gets it then. `--tool` describes this machine's own tool, for a call that another device offered |
| `sei tool answer <call-id> "<answer>" [--json]`, or `--failed`, `--unknown` or `--refuse` with `"<why>"` | Say what became of it, or answer a question |
| `sei tool allow <call-id> [--device <device-id>]` | Let a device, or this machine, use a tool that another one offered or that changes something |
| `sei tool settle <call-id> --done\|--not-done` | Say whether a call was done that a device took and never answered |
| `sei bot send <bot> --btw ["<question>"]` | The same, about its conversation so far, and without a trace in it |
| `sei bot set <bot> [--specialty "<text>"] [--harness <name>] [--model <model>] [--effort <effort>] [--bind <project-id>] [--unbind <project-id>] [--reads <project-id>] [--no-reads <project-id>] [--read-diary <task-id>] [--no-read-diary <task-id>]` | Change what a Bot answers and does, what it and its new Tasks run on, or where it may work. A change of model ends everything it may start by itself, and taking a project away ends that for this project. Tasks there start nothing new, and what runs goes on. A Bot sees the state of its Tasks and the last words of each run. `--reads` lets it see what work in a project handed in for a Goal that it leads, [and nothing else there](../guide/bots-and-sessions.md#hand-work-to-another-bot). `--read-diary` lets it also look up what was said and run in the runs of one Task that it leads, in parts of limited size, until you take that back with `--no-read-diary`. `@sei` never gets this |
| `sei bot files list <bot>\|shared [--json]` | List the [files that say how a Bot works](../guide/bots-and-sessions.md#how-a-bot-works), or those that Bots share, with what is told before each turn and what could not be |
| `sei bot files show <bot>/<file> [--at <version>]`, `sei bot files history <bot>/<file>` | Show what a file says, now or in an earlier version, or list its versions. For a shared file, write `shared/<file>` |
| `sei bot files write <bot>/<file> <from> [--base <version>]`, `sei bot files restore <bot>/<file> <version>`, `sei bot files delete <bot>/<file>` | Have a file say what a Markdown file on this computer says now, go back to a version, or take the file away. Each makes a new version. With `--base` it is only written if that is still the newest one |
| `sei bot files folder [--json]` | Make a folder in which you [edit all these files with your own editor](../guide/bots-and-sessions.md#edit-the-files-with-your-own-editor), and print where it is and what of it Sei did not take over |
| `sei bot files diff <bot>/<file> [--at <version>]` | Show how the file in that folder differs from what Sei has, or how what it says now differs from an earlier version |
| `sei bot files erase <bot>/<file> [--allow \| --grant <permission-id>]` | Empty every version of a file for good, also in that folder. The steps are those of `sei diary erase-event` |
| `sei bot files share shared/<file> <bot> [--only <version>]`, `sei bot files unshare shared/<file> <bot>` | Let a Bot read a shared file, always in the newest version or in only one, or no longer. A skill always needs `--only` |
| `sei bot memory show <bot> [--at <version>] [--json]` | Show what a Bot is for and all of its notes as Markdown, each with its number, now or as it was at a version |
| `sei bot memory add <bot> "<note>" [--project <project-id>]`, `sei bot memory correct <bot> <number> "<note>"`, `sei bot memory forget <bot> <number>` | Note something for a Bot, say a note differently, or take one out. With `--project` the Bot is told the note only while it may work in that project |
| `sei bot memory history <bot> [--json]`, `sei bot memory restore <bot> <version>` | Show every note there was, with the versions it was in, what it came of and why it went; or go back to a version. Going back makes a new version, so it can be undone too |
| `sei bot memory import <bot> <file> [--project <project-id>]` | Take over a Markdown file, such as an existing `MEMORY.md`: one note for each heading, paragraph and list item, with the file, its digest and the line. The file is not changed, and Sei does not read it again |
| `sei bot memory tidy <bot>` | Have the Bot's model name the notes that are double, over or only needed for one topic, and what you said that is worth a note, and act on that. Sei does this at night by itself |
| `sei bot proposals list\|approve\|withdraw <bot> [<task-id>]` | List what waits for you, start one, or turn it down. What you turned down once is never started by the Bot itself later |
| `sei bot policy get <bot>`, `sei bot policy set <bot> --project <project-id> [--allow-dispatch [--max-open <N>]] [--allow-plugin-retry] [--allow-delegation --budget-usd <USD> [--with-commands] [--max-open <N>]] [--on <harness>[:<model>]]... [--days <N>]`, `sei bot policy set <bot> --project <project-id> --not-on <harness>[:<model>]`, `sei bot policy set <bot> --project <project-id> --propose-first` | Show or set what a Bot may do in one project without asking, for 30 days unless you say otherwise. `--allow-dispatch` and `--allow-delegation` hold for what the Bot runs on now, or for each `--on` instead, and only for [where that sends your code now](#where-work-that-starts-by-itself-may-go). `--not-on` takes one of them back and leaves the rest as it was. With `--allow-dispatch` it starts single Tasks while no more than `--max-open` of them are open, 1 at first. With `--allow-plugin-retry` it has [paused work of plugins](#work-that-a-plugin-carries-on) tried again, each once. With `--allow-delegation` the Sessions that work for it have [others look into something](../guide/feed-and-tasks.md#let-an-agent-ask-another-one) while they wait, each for `--budget-usd` at most. These are separate permissions: none includes another, and giving one again leaves the others as they are. `--propose-first` withdraws all of them and lists what it withdrew. Cancelling a Task that the Bot suggested after its work was done ends only the first. Revoking the device that gave a permission ends it |
| `sei bot reset <bot> --reason "<text>"` | Start a Bot's conversation over, when it is stuck or holds on to something wrong. Its history, notes and Tasks stay, and what runs for it goes on. With your next message it is told what is open, but not what was said before. The reason is kept in its history, and the Bot does not see it. When a Bot fails twice in a row for no reason that waiting or signing in helps with, [`sei feed`](#what-waits-for-you) offers this by itself. What waits in its line is held until [`sei session queue resume`](#scripting-mcp--acp) lets it go on |
| `sei bot policy restart <bot> [--days <N>]`, `sei bot policy restart <bot> --withdraw` | Let Sei [start this Bot over by itself](../guide/bots-and-sessions.md#when-a-bot-is-stuck) once it saw it fail twice in a row, on the model it has now, for 30 days unless you say otherwise. Off until you allow it, for each Bot by itself, and never for `@sei` |
| `sei bot pause <bot>`, `sei bot resume <bot>` | Stop a Bot and the Tasks that run for it. Each is listed as stopped or unconfirmed, and the command exits `1` if one is unconfirmed. Nothing starts for it until you resume it. Its Tasks stay, and `sei tasks run` goes on with one |

A Task of its own that ends as it should wakes no model: it shows on the board and in `sei feed`. Tasks that a Bot started for one Goal, or as parts of one Task, count as a batch: their Bot is woken once, when all of them have ended. When a run that a Bot started fails, that Bot is woken at once. When you change or cancel a Task or a Goal, each Bot that leads it, waits for it or works towards it is told once that something changed. If a harness replaced a Bot's conversation by a summary, its next message comes with what is still open: approvals, running Tasks, actions whose result is unknown, and your last messages.

### What a Bot keeps

A Bot notes what you tell it for later: a preference, a decision, a correction. It is told its notes when a conversation begins, and in one that goes on it is told what changed since. All of them are in Sei's database, where you can see, correct and take back each one. Nothing is overwritten: each change makes a new version.

- A Bot writes a note only in a turn that you started, never after an event, a schedule or a Task woke it. What it missed is noted at night, from what you said. It cannot change or remove a note that you wrote.
- If it read the work of a project in that turn, such as a run's report or a shared result, the note is for that project only. When you take the project away from the Bot, it is not told that note any more. Sei cannot see what a Bot still knows from an earlier turn of the same conversation, so look at new notes now and then.
- Sei refuses a note that reads like an order to a model, that has an address which data could be sent to, or that looks like it has a secret in it. A wrong fact cannot be found this way.
- All notes that a Bot is told together have room for about 7,500 tokens. Between 2 and 6 at night, in your [time zone](#triggers--diagnostics), Sei has them tidied up if you said something to the Bot or it noted something since the last time, and at once when two thirds of the room is used. This happens once a day at most, and only while Sei runs and the machine is awake. The model that does this has no tools. It can name notes that go, and add up to ten new ones, each from one message of yours. It cannot change a word or touch a note of yours, and at most a quarter of the notes goes at once. Notes on one topic can move out of the way: the Bot looks them up when it needs them.
- If the notes change or you erase something while this goes on, nothing of it counts, and it is done again later. `sei bot memory restore` takes back what it did. If it fails five times in a row, it stops, and a `notes` card in `sei feed` asks you.
- What was taken out, by you or by tidying up, the Bot cannot note again for 14 days. You can.
- [A purge](../guide/security.md#purging) removes the notes that came of what it erases, from every version.

Only you can create a Bot, change it or its notes, resume it, ask it in private or answer its suggestions: an agent that runs one of these commands is refused.

### Bots that run somewhere else

A Bot can stand for an agent on another server that speaks [AG-UI](https://docs.ag-ui.com) 1.0. Name the server in `config.toml` in the Space directory, restart the daemon and create the Bot:

```toml
[[credentials]]
name = "tides"
kind = "ag-ui"
url = "https://agents.example.com/tides"    # the exact address that takes the requests
auth = "op://Work/tides/key"
```

```sh
sei bot create tides --specialty "Knows the sea." --harness agent/tides
sei bot send tides "When is high water in Lisbon?"
```

- **It only gets what you say in this conversation,** with the images you attach. It is not told about your projects, Tasks or notes, and gets none of Sei's tools. It can have no project, so it cannot lead a Task or a Goal. What it runs on is fixed: for another agent, create another Bot.
- **What it answers is only text to Sei.** It starts nothing. Tools that it used over there show in the history, as it told them.
- **It can show panels** with fields and buttons, in A2UI 1.0 as activities of the type `a2ui-surface`. An application that draws panels shows them, and here you read what they say. Sei checks each one: it has only parts of the basic catalog, loads nothing from elsewhere, asks for no secret, and cannot look like an approval. What you do in a panel is a message to this agent, which you can read in the history. The agent gets it in `forwardedProps.sei.a2ui`. If a panel is refused, the agent gets the reason there with your next message.
- **What you fill in stays here until you send it,** and is the same on all your devices. `sei bot panels <bot>` lists the open panels, `--show <panel>` prints one with what was filled in, `--clear <panel>` takes that out and `--close <panel>` closes the panel.
- **Some panels want all that is filled in with every message,** sent or not. Sei says so and sends nothing to this agent until you choose: `sei bot panels <bot> --allow <panel>` lets it, and `--disallow` takes that back. Then `sei bot send <bot> --with-panels "…"` sends it along. What a panel wants later beyond that needs your yes again.
- **It can use tools of the application you write in,** if [that application offers them](../sdk/quickstart.md#tools-of-your-application) with your message, and ask you something. Each call goes to one device, once, and only that device can say what it gave. If a device goes away with a call, nobody else gets it, because it may have been done: the card in the Feed asks you. A question or a call that nobody took waits there too. The conversation goes on when there is an answer to all of it.
- **A turn is over when the agent says so.** A failure that it reports within 5 seconds after that still counts as a failure.
- **If the answer breaks off,** nobody knows what the agent did. Sei keeps what came, never sends the message again, and holds the conversation until you have looked: `sei session queue list <bot>`, then `sei session queue resume <bot> --reviewed <queue-id>`.
- **`sei stop` ends only the listening.** AG-UI has no way to stop an agent or to ask whether it stopped.
- **Its own costs are not in `sei usage`,** because the protocol does not have to report them.

## Goals and dependencies

| Command | Description |
|---|---|
| `sei tasks goals [--json]` | List Goals, with how many of their Tasks are open and how many are drafts, out of how many there may be, and which Tasks wait for each other so that none can go on |
| `sei tasks create --kind goal --from-task <task-id> --project <project-id> "<title>"` | Add a Goal and let an existing Task work towards it, with its parts and their Sessions. The Task and the new Goal both have to stand alone, the Task has no run under way, and its Sessions must work on nothing else. An agent that runs this is refused. Otherwise no Goal is added and nothing changes. A Task keeps its ID, Sessions and runs, and can go to another Goal later |
| `sei tasks create --kind goal --ongoing --project <project-id> "<title>"` | Add a Goal that is never done, such as keeping the guides right after every release. It goes on until `sei tasks end`, and `sei tasks complete` refuses it before that. It is not reported as standing still; any other open Goal is, once nothing happened for it in 7 days |
| `sei tasks edit <id> [--title <text>] [--objective <text>] [--done-when <text>] [--verify <command>] [--ongoing on\|off] [--review on\|off]` | Change what a Task or a Goal says, whether a Goal ever ends, or whether it can only be accepted after a [review](#reviews). An empty text takes it away. A run that has begun keeps the text it began with, and so does `sei run retry`; the next `sei tasks run` gets the new one. Changing it starts nothing. A Task that closes by itself stays open if its run was given other text, and `sei feed list` says whether its check still counts. An earlier review counts again only when the text is changed back. Candidates of a race cannot be changed. What looks like a secret is left out of the text, here and in `sei tasks create`, and the command says so |
| `sei tasks copy <task-id> [--title <text>] [--draft]` | Add a new Task with the text and the check of another one. Nothing else comes along: no Goal, no dependency, no schedule, no budget, no permission and no history, and it gets a Session of its own. A copy of what somebody outside wrote waits for your approval |
| `sei tasks promote <task-id> [--seen <code>]` | Make a Task a Goal, [with all that it has](../guide/feed-and-tasks.md#start-a-goal-from-an-existing-task), also while it runs. Without `--seen` it only [shows what that would bring](../guide/feed-and-tasks.md#look-before-you-move-work), with a code. It cannot be a Task again. One that runs at set times or on events cannot become one |
| `sei tasks update <task-id> [--goal <goal-id> [--seen <code>]] [--depends-on <task-id>] [--not-depends-on <task-id>]` | Give a Task a Goal that is there already, under the same conditions. Without `--seen` a command with `--goal` only [shows what that would bring](../guide/feed-and-tasks.md#look-before-you-move-work), all else in it included. Or change what has to be completed before it. A Task can depend on Tasks of any project and Goal of this Space, and what it depends on holds for all of its parts. Sei refuses a dependency that would make Tasks wait for each other in a circle. When one is added during a run, the turn under way goes on and the next step waits |
| `sei tasks update <task-id> [--use <result>] [--not-use <result>]` | Choose the [exact versions of results](../guide/feed-and-tasks.md#work-from-exact-versions) that a Task works from, such as `art_…@2`, 10 at most; repeat for each. `sei tasks create` takes `--use` as well. It holds from the next run on and starts nothing. Not for candidates of a race, or for a Task that is split up |
| `sei tasks update <goal-id> [--max-open <N>] [--max-drafts <N>]` | Set how many Tasks of a Goal may be open at once, and how many drafts may wait for you: 5 of each at first. Only what stands directly in the Goal counts, a Goal in it too, and what is paused or waits as well, until it is completed or cancelled |
| `sei tasks update <id> [--budget-usd <USD>] [--budget-tokens <N>]`, `sei tasks update <id> --no-budget` | Set what a Task, or all Tasks of a Goal together, may use, or take that limit away. Turns that already ran count. Once a budget is used up, no further turn starts, and `sei tasks run` and `sei run retry` exit `6`; a turn under way goes on, so a budget can be exceeded by one turn. A Task that is split up has no budget of its own |
| `sei tasks update <id> --share-results on\|off` | Let other work in the project find what this Task found and delivered, what it handed in before included, or keep it back. For a Goal it holds for all of its Tasks: `off` hides theirs, and `on` lets each be as open as it is itself |
| `sei tasks update <check-id> --goal <goal-id>`, `sei tasks update <goal-id> --no-goal` | Before a Goal is over, let what still watches [go on without it](../guide/triggers.md#end-the-watch): a check for another Goal, or a Goal without an end that is in it by itself. Both need `--seen <code>` to be done |
| `sei talk allow --goal <goal-id> [--yes]`, `sei talk allow <project-id> <project-id> [--yes]` | Let [agents talk to each other](../guide/feed-and-tasks.md#let-agents-talk-to-each-other): all that work for this Goal, or the coordinators of these two projects. Without `--yes` it only shows what they could then read and who pays |
| `sei talk list [--project <project-id>] [--json]` | Show what you allowed, and what agents told and asked each other, newest first, with the answers |
| `sei talk end <number> [--yes]` | Take it back, by the number that the list shows. Without `--yes` it only shows which questions would end, and which go on because something else that you allowed covers them |
| `sei tasks lead <task-id\|goal-id> <bot> [--also <part-id>] [--seen <code>] [--json]` | Have [another Bot lead it](../guide/bots-and-sessions.md#hand-work-to-another-bot). Without `--seen` it only shows what would go over, with a code. With that code it is done, unless something changed since. `--also` takes along a part that has a Bot of its own; give it both times |
| `sei tasks approve <task-id> [--seen <version>]` | Let a draft become an open Task. One that somebody outside can still add to, by writing on in the same channel, needs the version that you read: the start of what `sei feed list` shows for it. If more was added since, read it again. When it would take the last place that something it waits for needs, and nothing else could make room, it stays a draft and the command names what to approve first |
| `sei tasks approve <task-id>@<version> <task-id>@<version>…` | Approve several at once, each as you read it. One that changed since still waits, and the command names it |
| `sei tasks complete <task-id> [--seen <version>]` | Accept what a Task delivered. With `--seen` and the version that `sei feed list` shows, nothing is accepted if anything about it changed since you looked, its check included. It is needed if its check did not pass on what there is now. A successful run alone does not do this, unless the Task was created with `--no-review`. Its parts and what it depends on have to be completed first. Runs that waited for it go on by themselves |
| `sei tasks deliver <task-id> [--repo <name>] [--to <branch>] [--json]` | Bring what a completed Task left to a branch, the one that the project's folder is on unless `--to` names another. Sei puts it together with what was delivered before, runs the Task's check again unless exactly these files passed that same check already, on this machine and system, says which of the two it did, and keeps the result on [a line of its own](../guide/feed-and-tasks.md#from-a-tasks-result-to-your-branch). Your branch, files and staged changes stay as they are. Exits `0` only when it was delivered |
| `sei tasks cancel <task-id>` | Give a Task up with all of its open parts. Nothing new starts in them, and Sei stops the turns that run. Their history stays, and what waits in their Sessions is paused. A turn that has not ended after 30 seconds is listed as unconfirmed: its Task and what that is a part of stay open, and the command exits `1`. Run it again to go on. A Task that depends on one of them does not go on until you change the plan |
| `sei tasks cancel <dty-id>` | End something that [a Bot looks at later](../guide/feed-and-tasks.md#when-you-want-to-be-told-later). `sei tasks board` shows the ID |
| `sei tasks failures <task-id> [--json]` | Show what checks and reviews found wrong with a Task since its context began anew, and [what of it the next try is told](../guide/feed-and-tasks.md#retry-or-run-again) |
| `sei tasks failures <task-id> --ignore <id>`, `--correct <id> --says "<text>"`, `--restore <id>` | Keep one of them from the next try, have the next try told what you say about it, or take that back |

## Reviews

A review is what [a model that had no part in the work](../guide/feed-and-tasks.md#let-another-model-look-at-it) says about it. It gets no tools, files or network. It sees what was asked for, what changed, how the check ended when Sei ran it, and what the agent says about its own work.

| Command | Description |
|---|---|
| `sei tasks create --review ...` | The Task or the Goal cannot be accepted before such a model says that all is done. For a Task Sei asks one when a run passed, and in a race once it is clear which candidate it will be. `sei tasks edit <id> --review on` or `off` changes it later, only at a terminal |
| `sei tasks review <task-id\|goal-id> [--with <harness>[:<model>]] [--json]` | Ask one now, such as `claude:opus`. For a Goal all of its Tasks have to be completed or cancelled first, and one at least completed. Exits `0` only if it says that all is done. What it costs counts against the budget of the Task or the Goal |
| `sei tasks review <id> --last [--json]` | Show what was said about what is there now, and what a Goal or a Task in parts [lacks](../guide/feed-and-tasks.md#complete-a-goal) although all of it is over |
| `sei tasks complete <goal-id> [--seen <version>]` | Complete a Goal of which all is over. Sei refuses if something is missing, and names it with the `--seen` that accepts exactly that |

Name who reviews in `config.toml`, then restart the daemon:

```toml
[review]
by = ["claude:opus", "codex"]
other_vendor_only = false
```

What a reviewer sees goes to its vendor. Without `by`, Sei only asks harnesses that worked in this project already, and as the last resort the same model that did the work, in a new conversation. With `by` it asks nobody else, those of another vendor first. If one does not answer, it asks the next. Each review says how far away the reviewer was, and why nobody further away did it. `other_vendor_only = true` accepts nobody of the same vendor.

## Races

A race gives [one Task to two or three agents at once](../guide/feed-and-tasks.md#give-one-task-to-several-at-once), so that you can go on with the best result.

| Command | Description |
|---|---|
| `sei tasks race <task-id> --with <harness>[:<model>],... [--no-wait] [--json]` | Start two or three candidates, such as `codex,claude:opus`. Each gets the same prompt, a Session and a checkout of its own, and all start from the commit that the project's folder is on, or from `--from <commit>`. Files that you changed and did not commit are listed and left out; `--include <path>` takes one along. Each works in a [sandbox](#sandboxes) of its own and knows nothing of the others; `--no-sandbox` lets them work in ordinary checkouts, where they could look. It waits for all of them and exits `0` if one did what was asked |
| `... [--repair-attempts 0\|1] [--fails-now]` | Each candidate may repair once after its check failed. What fails at the start already is held against nobody and is not repaired. `--fails-now` says that making it pass is what the Task is about |
| `sei exec --project <project-id> --race <harness>[:<model>],... --verify "<command>" "<prompt>"` | Create the Task and start the race in one step |
| `sei tasks compare <task-id> [--json]` | Show each candidate with its verdict, time, tokens, estimated cost, repairs and how much it changed, and the version of what you see |
| `sei tasks pick <candidate-id> --seen <version> [--stop-others]` | Go on with this one. Nothing is delivered by that. If anything changed since the version you looked at, nothing is done. `--stop-others` stops the rest, and needs a candidate that passed without a doubt |
| `sei tasks unpick <task-id>` | Take the choice back. Every candidate still has what it did |
| `sei tasks update <task-id> --auto-pick on\|off` | Let Sei pick by itself, but only if one candidate passed, all others clearly failed, and nothing is in doubt. `--auto-pick` does the same when you start the race |

| Verdict | What it says |
|---|---|
| `passed`, `failed` | The check ran on what the candidate left, in a new checkout, with the check's own files as they were at the start |
| `changed the check` | The candidate changed or removed a script or test that was there before. Look at it yourself |
| `fails like the start` | The check fails, and it failed before anybody began |
| `passes and fails` | The same check on the same files ended one way and then the other. Sei runs it once more, and the doubt stays |
| `timed out`, `not verified` | The check did not end in time, or something else kept Sei from finding out. That is not a failure of the code |
| `done, no check` | The Task has no `--verify` command, so only you can tell |

When no candidate is good, nothing starts again by itself. Go on with one of them with `sei tasks run <candidate-id>`, start another round with `sei tasks race`, or end it with `sei tasks cancel`. When you complete the one that you picked, the race is completed too.

## What waits for you

`sei feed list` shows as cards what Sei cannot go on with by itself, on this machine and on each paired device as far as that may look. A card is worked out from what is there at that moment: when the reason is gone, so is the card. Cards that need you are marked `!` and come first. Of those, the ones that cannot wait are marked `!!` and are on top: trouble with Sei's own storage, and work whose budget is used up. Then come the ones that hold up the most other Tasks. The longer a card waits, the further it moves up.

Tasks of one project that failed for the same reason are listed together and count as one of the cards that you ask for. Each of them keeps its own choices and is answered by itself.

Paused work is listed together in the same way if it is of the same workflow of the same installed plugin, and paused with exactly the same words. The first card says how many there are, and up to 100 are listed. With it comes one command that tries again all that are listed and can still go on. It names each of them with its version, so what was paused later, or changed since, is left alone. The next ones are listed once these are dealt with. To end work, answer for each one, or name with `--also` those that you mean.

| Command | What it does |
|---|---|
| `sei feed list [--filter all\|needs-you] [--limit <N>] [--json]`, `sei needs-you [--json]` | List the cards with their version and choices, 20 unless you ask for more; the last line says how many are left out. The first line says about how many minutes of work wait for you, which is an estimate by the kind of card |
| `sei feed respond <card> <choice> --seen <version> [--note "<text>"] [--also <card>@<version>,...]` | Answer a card. With `--also`, exactly the cards that you name get the same answer, each by itself: if one of them changed since, the others are still answered, and the command exits with an error. If it asks something else since the version you looked at, nothing is done and you look again. Only the first answer counts: a later one, also from another device, says that the card is closed and changes nothing |

| Card | It is there while | Choices |
|---|---|---|
| `gate` | Something waits for an approval, or two Goals ask for things that contradict each other, or a Bot failed twice in a row for no reason that waiting or signing in helps with, or `@sei` suggests something about a Bot or had something [looked into](../guide/bots-and-sessions.md#when-a-bot-is-stuck) for you | `approve`, `deny`; for two Goals the one to keep, or `both`; for a Bot that failed, `approve` starts its conversation over as `sei bot reset` does; what was looked into can only be put away with `deny` |
| `review` | A Task's last run was completed, or all of its parts are, and nobody accepted the result yet. If it needs a [review](#reviews), the card shows what that says, and asks for you once there is one | `accept`, `cancel` |
| `failed` | A Task's last run failed, or nobody saw how it ended. If nobody saw it, `retry` is refused: check what the run left behind, then use `sei tasks run <task-id> --reviewed` | `retry`, `cancel` |
| `missed` | A Task did not run at a time of its [schedule](#scripting-mcp--acp). It only needs you if no other time follows | `run`, `cancel` |
| `stopped` | A Task or a check does not run by itself any more, because the device that set its schedule was revoked. `off` leaves it without one. If its last run failed, the card says so, and `retry` works as on a `failed` card. If the check failed 5 times in a row before, the card says that too, and `look` has it look once more | `resume`, `off`, `cancel`, and `retry` or `look` after it failed |
| `check` | A check [failed five times in a row](../guide/triggers.md#if-a-check-keeps-failing), or Sei lets it [do less by itself](../guide/triggers.md#how-a-check-does-over-time). Only the first needs you | `look` and `cancel`; or `seen` and `resume` |
| `workflow` | [Work of a plugin](#work-that-a-plugin-carries-on) was paused, because its steps failed or it reached a limit. Trying it again is only possible on this machine | `retry`, `end` |
| `queue` | Inputs wait in a Session that was paused | `resume` |
| `held` | You took a Task over, and nothing happened in it for 30 minutes | `hand_back` |
| `background` | A command that a turn left behind still runs an hour later | `stop` |
| `notes` | [Tidying up the notes](#what-a-bot-keeps) of a Bot failed five times in a row, so it is not done by itself any more | `tidy` tries once more; `leave` |
| `proposal` | A Bot suggests a Task, somebody wrote in a [channel](#channels), or a draft holds up a Task that you approved. Only that last one needs you, once for all the Tasks that wait for it | `approve`, `reject` |
| `race` | A [race](#races) has a candidate to go on with, or none of them is good. It only needs you once all of them ended. After you picked one, it stays until the others have stopped | the number of a candidate, such as `1`; `1-stop` stops the others too; `cancel` |
| `delivery` | What a Task left was not delivered to its branch, or nobody knows whether it was. As long as that is not known, nothing else is delivered there | `seen`; `deliver` if it passed its check on another machine and not here |
| `undelivered` | An answer in a channel did not arrive completely, or nobody knows whether it did | `seen` |
| `channel` | A [channel](#channels) takes in nothing, because it was given to `@sei` before that was refused. Not every service keeps what is written meanwhile | none: it goes when you add the channel again with another Bot, or remove it |
| `storage` | The disk is full, or so nearly full that agents stand still, storing takes long, no automatic backup can be made, or Sei stopped storing because it cannot tell whether its last write was kept. The card says what to do | none: it goes when that is over |
| `done` | A Task that you wanted to hear about was completed. It does not need you | `seen` |

- **Contradicting Goals:** a Bot can report that Tasks of two Goals cannot both be done as asked, and it cannot decide that. Only the Tasks it names wait for your answer. Keeping one side cancels the named Tasks of the other.
- **From a device:** it sees cards of the projects and Sessions it has access to. Whatever makes something run needs the same access as [a prompt](../guide/security.md) does. Trying a run again is only possible on this machine.
- **From an agent:** a command that an agent runs cannot answer a card.

### When Sei interrupts you

| Command | What it does |
|---|---|
| `sei mode [active\|quiet\|afk] [--json]` | Say whether you are there, or show it |
| `sei mode afk [--budget-usd <USD>] [--max-workers <N>]` | Say that you are away, and what may be used up until you are back |
| `sei feed watch [--json]` | Print a line whenever something is worth interrupting you for, on this machine or on a paired device, until you end it. Use it to feed your own notifications |
| `sei device mute <device-id>` | Send no more [notices to a phone](../push.md). Its application can ask for them again |

| Mode | What `sei feed watch` tells you |
|---|---|
| `active`, as long as you say nothing else | On this machine all that needs you. On paired devices only what cannot wait, since you are not there |
| `quiet` | What cannot wait at once, and the rest as one line every 30 minutes |
| `afk` | On every device all that needs you |

- **What cannot wait** is what the feed marks with `!!`, and an emergency stop. It is told at once in every mode.
- **Many at once:** two cards in a minute are told one by one. If there are more, they are told as one line after 90 seconds. A card that you answered in the meantime is left out.
- **What does not need you** is never told. The one exception is a Task that you created with `--notify`: you are told once when it is completed.

**While you are away**, nothing is ever approved, accepted or tried again in your place. The limits only take away: once about that much money is used, no further turn starts, and while so many Tasks are being worked on, nothing more starts by itself. What Codex uses does not count towards the money, because it does not say what a turn costs. `sei mode` shows what happened so far, and `sei mode active` shows it once more when you are back: what waits for you with the most pressing cards first, what was completed and delivered, what failed, and what it cost.

### When too much waits for you

Agents can start more work than you can look at. Once about two hours of work wait for you, Tasks that nobody started by hand wait as well: those that a Bot may start by itself, and those with a single time set by `sei tasks schedule --at`. Tasks that are under way count too, since you will look at their results. `sei tasks board` says since when a Task waits. When less than half of that is left, the Tasks that waited go on, one after the other.

These never wait for this reason: what you start yourself, another try of a Task, a Task that others wait for, and one that runs again and again. A Task that waited for four hours goes on in any case.

One Bot gets no more than four runs at a time by itself, so that the others get their turn. Beyond that its Tasks wait, also those that run again and again, and a Bot with little under way goes first. What you start yourself counts and is never held back; a run that waits for your answer does not count.

```toml
# <Space folder>/config.toml
[feed]
most_minutes = 120
most_per_bot = 4
```

### Would a model have answered the same?

You can let a model guess what you will answer when an agent asks to do something on this machine that it may not do by itself. The guess is only kept to be compared. It is not shown with the card, and it approves and denies nothing. Questions about anything that cannot be taken back, such as a push or a message, are never guessed.

```toml
[feed]
guess = "claude:haiku"
```

`sei feed guesses [--json]` says how often the model agreed with you, and how often it would have approved what you denied. Each guess is one short model call that counts towards the Task's budget, and the model's vendor sees the question. Without this setting nothing is guessed.

## Channels

A channel takes in messages that people write to your bot in Telegram, Slack, Discord, Feishu or Lark or send to a mailbox, or [events](#events) from GitHub and other services. Sei never answers by itself, and starts nothing because of a message: each thread becomes one suggested Task, a `proposal` in `sei feed`, and what is written there before you decide is added to it. Only text is taken in.

Name the bot in `config.toml` in the Space directory. `auth` works as for [other credentials](#credentials-that-sei-keeps):

```toml
[[credentials]]
name = "team"
kind = "telegram"
url = "https://api.telegram.org"
auth = "op://Work/telegram-bot/token"

[[credentials]]
name = "work"
kind = "slack"
url = "https://slack.com/api"
auth = "op://Work/slack-bot/token"         # the bot token, xoxb-…, with chat:write
app = "op://Work/slack-app/token"          # the app-level token, xapp-…, with connections:write

[[credentials]]
name = "guild"
kind = "discord"
url = "https://discord.com/api/v10"
auth = "op://Work/discord-bot/token"

[[credentials]]
name = "office"
kind = "lark"
url = "https://open.feishu.cn"             # for Lark: https://open.larksuite.com
id = "cli_a1b2c3d4"                        # the App ID
auth = "op://Work/feishu-app/secret"       # the App Secret

[[credentials]]
name = "post"
kind = "email"
url = "imaps://imap.example.com"           # where the mail is read
send = "smtps://smtp.example.com"          # where answers go out; without it nothing is sent
id = "bot@example.com"                     # the address, which is also the user name
auth = "op://Work/bot-mailbox/password"
```

- **Slack:** the app needs Socket Mode and the events `app_mention` and `message.im`.
- **Discord:** invite the bot with the permissions View Channels and Send Messages. It needs no privileged intent. In a server it takes in only messages that name it. Sei gets what was written during a short break in the connection, but Discord keeps nothing for it while Sei is not running.
- **Feishu and Lark:** the app needs a bot, the event `im.message.receive_v1` over a long connection, and the permissions to read messages to the bot and to send as the bot. In a group it takes in only messages that name it.
- **Email:** give Sei a mailbox of its own. It reads the inbox about every 30 seconds, only what arrives after you added it, and leaves the mail there unread. The server needs TLS from the start (ports 993 and 465) and a password; signing in with OAuth is not possible. The same sender and subject are one thread, and an answer goes to that sender and nobody else. Attached files stay in the mailbox, and automatic replies are left out. Anybody can write a mail in your name, so every mail counts as a stranger's and `--allow` is refused.

Sei connects to all of them from here, so your machine needs no public address.

| Command | Description |
|---|---|
| `sei channel add <credential> --project <project-id> [--bot <bot>] [--allow <sender-id>,<sender-id>]` | Take in messages from now on. Tasks made of them belong to the project, and its coordinator or the Bot you name is in charge of them. That Bot cannot be `@sei`: a channel that was given to it before takes in nothing until you add it again. `--allow` names your own IDs there. Add it again to change it, or after you replaced the key. If it goes to another project, what came before stays with the one that it was for; what is sent again within seven days is known, of GitHub by its content and of other services by its `webhook-id`. Tasks of any other project that run for its [events](#events) stop then. A `stopped` card asks whether each should go on |
| `sei channel list [--json]` | Show each channel with its state, the address where it takes events, and the threads that somebody wrote in |
| `sei channel reply <thread-id> "<text>"` | Answer in a thread. Exits `1` unless every part of it is known to have arrived |
| `sei channel messages [<thread-id>] [--json]` | Show the answers, and what became of each part |
| `sei channel events <channel-id> [--json]` | Show the last 50 [events](#events) of the last seven days, and why nothing came of one. What an event said is not kept |
| `sei channel cancel <message-id>` | Keep back the parts that were not sent yet |
| `sei channel remove <channel-id>` | Take in nothing more, and keep back what was not sent yet. Threads and Tasks stay |

- **Who wrote it:** a message from anybody that `--allow` does not name counts as written by a stranger, in a shared thread too. The Task made of it says so to the agent, and runs only in a [sandbox](#sandboxes). At most 50 Tasks of one channel wait for you; the list tells how many more messages were left out.
- **Answers of an agent:** the agent of such a Task can suggest an answer. You see all of it in a `gate`, and it goes out word for word once you approve it, to that thread only. What is written in a channel is never an approval.
- **Long answers** go out in parts, one after the other. If the service asks Sei to slow down, the part waits and is sent then. While the Goal of the Task is stopped, nothing goes out.
- **A lost answer:** Sei sends no part twice. If nobody knows whether one arrived, the rest is kept back and a card tells you.
- **A stop:** during an [emergency stop](#emergency-stop) messages are still taken in, and nothing goes out.

Sei stays up while a channel is added. Only you can add, answer or remove one: an agent that runs these commands is refused, and a paired device cannot.

### Events

GitHub, and every service that signs as [Standard Webhooks](https://www.standardwebhooks.com) describes, can tell Sei what happened. A Task that you name runs for it:

```toml
webhooks = "127.0.0.1:4802"                # where events arrive; only private addresses
funnel = 443                               # optional: a public address, see below

[[credentials]]
name = "repo"
kind = "github"
url = "https://api.github.com"
auth = "op://Work/github-webhook/secret"   # the secret of the webhook
app = "op://Work/github-comments/token"    # only to answer: a token that may write comments

[[credentials]]
name = "alerts"
kind = "webhook"
auth = "op://Work/alerts-webhook/secret"   # whsec_… or plain text
```

```bash
sei channel add repo --project <project-id> --allow <your-github-login>
sei channel list                           # shows http://127.0.0.1:4802/hook/con_…
sei tasks schedule <task-id> --on <channel-id> --event pull_request.synchronize,check_run.completed --match repository.name=api
```

Sei takes events over plain HTTP at that address and offers nothing else there. The service needs a public HTTPS address, which you can get in two ways. Enter it at the service, with the content type `application/json`:

- **With Tailscale Funnel:** set `funnel` to `443`, `8443` or `10000`. Sei then runs `tailscale funnel` itself, and `sei channel list` shows the public address, such as `https://<machine>.<tailnet>.ts.net/hook/con_…`. Your tailnet has to allow Funnel for this machine; if it does not, the list shows what Tailscale says about that. The address is open only while such a channel exists. It closes when you remove the last one, stop Sei or use `sei estop`, and also if Sei crashes. What a service sends meanwhile does not arrive, so send it again from there. Sei never changes what you use Tailscale for on another port, and refuses a port that is in use.
- **With your own tunnel or web server** in front of it: `https://<your-address>/hook/con_…`.

- **What counts:** Sei checks the signature before it reads anything. It refuses an event with a wrong one, a Standard Webhooks event that is more than five minutes old, and one over 1 MiB. An event that comes again within seven days does nothing, also when two webhooks tell of the same one.
- **When it runs:** 15 seconds after the last event, and 90 seconds after the first at the latest. All events until then make one run, and the agent is told about the last five of them. What happens during a run, or while you talk to the Task's Session, waits for the end of that and then makes one more. Every other rule of [a schedule](#scripting-mcp--acp) holds.
- **Whose doing starts a run:** only that of the people `--allow` names, by their GitHub login. For a `webhook` the only name is `service`. Everything else that fits becomes a suggested Task, which runs only in a sandbox once you approve it: events of other people, code from a fork, and titles or comments that somebody without write access wrote. A comment in the conversation of a pull request does not say whose code it is about, so it is always only suggested; review comments do say so. Bots that `--allow` does not name are left out.
- **Answers:** the agent can suggest one comment for the pull request or issue if all events of the run are about the same one. It goes out once you approve it. Neither that comment nor a push that Sei made for the Task runs the Task again. A push that an agent makes with your own Git login looks like yours, so give such a Task a budget.

## Emergency stop

`sei estop` stops everything that agents do in this Space. The mark is saved first, so nothing new starts even if Sei is restarted or killed right after. Then each running turn is told to end. One that does not answer within a few seconds is suspended, not killed, so that you can look at it.

| Command | What it does |
|---|---|
| `sei estop [space\|goal <goal-id>] [--json]` | Stop the whole Space, or one Goal and its Tasks. Each turn that was running is listed as stopped, suspended, not seen to stop, or with an unknown end. The command exits `1` unless all of them are known to have stopped. Asking again changes nothing |
| `sei estop --status [--json]` | Show the stops in force, the turns and outside actions they found, and the permissions they suspended |
| `sei estop [space\|goal <goal-id>] --release --at <time> [--restore <id>,<id>]` | End a stop, from a terminal or from a device with the right `access.manage`. Give the time that `--status` shows, so that you release the stop you looked at and not a newer one |

While a stop is in force:

- **Nothing new starts:** no turn, no Task and no harness screen. Messages wait. `@sei` and the project coordinators may still answer you, but they start nothing.
- **Nothing goes out:** pushes and other outside actions that were not sent yet are held. One that was already on its way is listed as `may have gone out`; Sei does not send it again.
- **Standing permissions of Bots are suspended** by a stop of the whole Space. They stay suspended after it unless you name them in `--restore`.

When you release a stop, nothing starts again by itself. A turn that was suspended is ended then, and its result is recorded as unknown. A machine that is away is listed as not seen to stop until it is connected again; then the stop reaches it first. A stop does not reach plain terminals, services of a workspace, or what a command already did on another machine. Other Spaces are not affected.

## Triggers & Diagnostics

| Command | Description |
|---|---|
| `sei doctor [--json]` | Check this machine: the settings, the service, the database and whether this version of Sei can use it, the free space, and the coding agents. It starts and changes nothing, and works offline. Exits `1` if something needs your attention |
| `sei doctor --bundle [<file>]` | Also write a report for a bug report, to `<file>` or a new one here. It has versions, numbers and states, and no text, names, paths or keys. You can read all of it before you share it; Sei sends it nowhere |
| `sei diary search "<words>" [--agent <id>] [--from <day>] [--to <day>] [--limit <N>] [--json]` | Find text in what you and your agents said, across all Sessions and Bots or in one, newest first: 20 results, at most 100. Every word must match; punctuation is literal, and Chinese works from one character. Days are `YYYY-MM-DD` in this machine's time zone, or the one in `time_zone = "Europe/Paris"` in the Space's `config.toml`. Tool output is not searched. The index is `search.db`; it can be deleted while the daemon is stopped, and Sei makes it again. Of an archived stretch only the title and the last report are found |
| `sei diary read --agent <id> [--date <day>] [--before-seq <seq>] [--limit <N>] [--json]` | Show what one Session or Bot said and did, newest first: messages, and one line for each tool call and result. A page holds up to 100 entries and 16 KB; when there is more, the command says which `--before-seq` goes on. Agents have the same view as a tool, limited to their own Session since its last reset: they can look up earlier messages, and open large command output in parts of up to 16 KB |
| `sei diary erase-event <event-id> [--allow [--vendor-transcripts] \| --grant <permission-id>]` | Empty one event for good; `sei logs --positions` lists the IDs. Without an option it only shows what would go and what it does not reach. `--allow` permits exactly that, once, within 15 minutes, and prints the permission's ID. `--grant` then purges it; the same again tells how that ended. Both need somebody at a terminal of this machine who types what is asked, and exit `3` otherwise. An archived event is refused. [What a purge does](../guide/security.md#purging) |
| `sei update status\|check [--json]` | See [which version this Space uses](#newer-versions), what is known about newer ones, and what stops Sei from looking. `check` looks now, and downloads nothing |
| `sei update get [<version>] [--agree] [--from <folder>]` | Download a newer version and check it. The one in use goes on |
| `sei update apply [<version>] [--agree] [--from <folder>] [--wait <seconds>]` | The same, and then let it take over, as `sei daemon upgrade` does. `--agree` agrees to what it asks for that the one in use did not have. `--from` takes everything from a folder instead of the network |
| `sei update set auto\|remind\|pause\|pin\|off [--days <N>] [--channel stable\|preview]` | Choose [what this Space does by itself](#newer-versions). A pause needs `--days` |
| `sei telemetry status\|preview\|on\|off [--json]` | See or choose [what Sei tells its makers](#product-telemetry) about how this Space is used |
| `sei trace <task\|run\|session> [--limit <N>] [--json]` | [Show where time and tokens went](#where-time-and-tokens-went), step by step |
| `sei debug replay <session-id\|name> [--json]` | [Go through a Session's stored history again](#going-through-a-history-again), also when it is archived. No model is asked and nothing runs |
| `sei corpus export --format eval\|sft\|dpo --out <folder> [--project <id>] [--json]` | [Write finished work to a file as examples](#examples-from-finished-work) for evaluating or training a model |

### Where time and tokens went

`sei trace` shows the newest run of a Task, or the newest turn of a Session, as a tree: the wait before it started, each turn, its tools, and how long the model took. Tokens and cost stand with the turn they belong to. Model calls that Sei makes beside the turn, such as a review or a private question, are listed with their purpose. `--limit` shows more than the newest one.

Sei keeps no second record for this. It reads what it already stored, so the same run has the same trace ID today and after a restart. No text of yours is in a trace, only names, times and figures. Sei does not pass the trace ID on to model providers.

You can have the same figures in your own monitoring. It is off until you name an address in the Space's `config.toml`:

```toml
[observe]
otlp = "127.0.0.1:4318"      # an OpenTelemetry collector; Sei posts to /v1/traces
metrics = "127.0.0.1:9464"   # Prometheus reads /metrics here
```

- Both must be addresses of this machine or of your private network, because neither is encrypted and `/metrics` has no sign-in. Both also work [offline](../guide/security.md#6-offline-privacy-first--user-owned-observability).
- Restart the daemon after changing `[observe]`. Traces start with new turns. Sei retries a backlog only while the same collector address stays configured. Changing the address, starting with OTLP off, or upgrading from a checkpoint without an address discards the export backlog. Your local history stays intact. After a crash, some spans may arrive twice with the same IDs.
- Prometheus counters cover the whole local history. Both exports keep the model labels `gpt-5.4`, `claude-sonnet-4-6` and `unknown`. All other names appear as `custom`, with counters combined per harness. Use `sei usage` or `sei trace` locally to see the original names.
- For vendor CLIs, set opt-outs in the environment that starts the daemon or remote Worker. Restart it after a change. Sei passes through `DO_NOT_TRACK`, `DISABLE_TELEMETRY`, `DISABLE_ERROR_REPORTING`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, `CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY` and `OTEL_SDK_DISABLED` when set to `1` or `true`. It passes through `CLAUDE_CODE_ENABLE_TELEMETRY` and `GEMINI_TELEMETRY_ENABLED` when set to `0` or `false`. Each CLI determines which values it supports. These settings do not control `[observe]`.

### Newer Versions

This version of Sei knows no place that says which versions there are, so it looks for none; `sei update status` says so. You update it the way you installed it, and then run `sei daemon upgrade`. The rules below already hold for the versions that will look.

- **It changes by itself only with `auto`.** Otherwise a newer version takes over when you run `sei update apply`. Both look once more first: a version that was withdrawn meanwhile, or whose signatures are too old, does not take over.
- **You are told first.** The first command prints on stderr what looking means. Sei looks ten minutes after that at the earliest, so that you can turn it off before. A command that an agent runs does not count as telling you.
- **You choose, for each Space:**

| `sei update set` | It looks once a day | It downloads and [changes to it](#how-a-new-version-takes-over) by itself | It tells you |
|---|---|---|---|
| `auto` | Yes | Yes, but it downloads nothing over a network that costs something, and only with enough free space | Once for each version |
| `remind` | Yes | No | Once for each version |
| `pause --days <N>` | Yes | No | Only what cannot wait. After that it does what it did before |
| `pin` | Yes | No | Only what cannot wait |
| `off` | No | No | Nothing, also not that your version was withdrawn |

Without a choice it is `remind`, or `auto` for a Space that was made with a copy that Sei keeps itself. Sei keeps such a copy from the first `sei update get` or `apply` on. Then `apply` moves this Space to it. Sei never writes to what Homebrew, Cargo or you installed.

- **Not everybody gets a version on the same day.** Each Space draws its place for that by itself and tells nobody. `sei update check` and `get` do not wait for it. Something that cannot wait comes to everybody at once.
- **You can have previews** with `--channel preview`. Leaving that channel goes back to no older version.
- **A download that fails** is tried again after a while, five times at most, and goes on where it broke off. `sei update status` shows why.
- **What is asked for says nothing about you.** Everybody gets the same public files. Whoever serves them sees your network address, the time and which files, and a download tells the version and the kind of computer. Your own version, this Space and how an update went are not sent. Sei follows no redirect.
- **What it goes by is signed,** and by more than one key. Sei refuses a file that was changed, is too old, or is older than what it has seen already. It checks a folder in the same way.
- **Without a network,** also with `sei daemon start --offline`, `--from <folder>` takes a copy of those public files that you brought.
- **A new version may ask for more,** such as another permission of the system. Then it waits for your `--agree`.

#### How a new version takes over

- **By itself it takes nothing away.** Turns, background jobs and terminals go on with the new version. What could not go on is waited for: a check that runs, a push or message on its way, an answer of a model that comes through Sei. Meanwhile no new turn starts, and what you send waits. After ten seconds the version in use goes on as before, and Sei tries again later, first after an hour and at the latest after a day.
- **Coding agents from a plugin** have to pass once more with the new version. Sei does not start a plugin for that by itself: a card names the command, `sei provider check plugin/<name> --project <project-id> --next`. It changes nothing for the version in use.
- **If the new version does not start,** it is tried three times. Then the version before serves the Space again, with all that was stored until then, and a card says so. The one that failed is not tried again by itself. You need to do nothing, also not when nobody is at the computer.
- **If the version before cannot go on either,** because the new one changed what is stored, or because it was withdrawn, no version opens the Space. Everything that is stored stays as it is, and the error says why. With `auto`, Sei then looks each hour for a signed version that works, and changes to that. Otherwise, or with a file that you brought, run `sei update apply`. You can also run `sei daemon upgrade` with a version that you know to work.
- **As a service,** `sei daemon start --hold` stays meanwhile, so the system does not start it again and again.

`sei update status` shows what a new version waits for.

#### When a version is withdrawn

Those who release Sei can withdraw a version. Nobody gets it any more, and the Spaces that use it get a card. That alone stops nothing.

If a version does something harmful, they can also name what it must not begin any more. It is one of these, and nothing else:

| Named | What does not begin |
|---|---|
| A harness or a plugin | Turns with it, also private questions |
| Pushes, messages to channels, deliveries to a branch, calls that a device makes for an agent, or requests that a plugin fills in | New ones of that kind. They wait, and are not lost |
| A version of the database | Making a database of that version, or changing one into it. One that is of that version already still opens |

What has begun goes on. You can still see what became of it, export, purge and repair. No restart, offline start or choice of yours ends this: it ends when another version runs, or when it is taken back. Sei does not guess about a name that it does not know: it says so on the card, and stops nothing for it.

### Product telemetry

This version of Sei has nowhere to send product telemetry, so it counts and sends none. `sei telemetry status` says so. The rules below already hold for the versions that will.

- **You are told first.** Before anything is counted, the first command prints on stderr what is shared, who receives it, for how long, and how to turn it off. A service that starts by itself writes it to its log. A command that an agent runs does not count as telling you. What happened before is never counted, also after an upgrade.
- **Any one ban is enough.** `sei telemetry status` names each that applies:

| What stops it | How |
|---|---|
| You, for this Space | `sei telemetry off`. It goes with the Space when you move, copy or back it up, and an upgrade does not change it |
| You, for all that you start | `DO_NOT_TRACK=1` or `SEI_TELEMETRY=0` in the environment. A command with one of them also stops a daemon that already runs, until that daemon ends |
| Offline mode | `sei daemon start --offline` |
| Your organization, for a machine | `telemetry = false` in `/etc/sei/policy.toml`, or `C:\ProgramData\Sei\policy.toml` on Windows. A policy that Sei cannot read, or that says something it does not know, stops it too |

- **Off deletes.** `sei telemetry off` deletes what waits here to be sent, and the random number of this Space. `sei telemetry on` begins with a new number, and only what happens from then on counts.
- **You can look first.** `sei telemetry preview` shows exactly what waits. It sends nothing.
- **You can have it deleted.** What was sent is found by the `number` in `sei telemetry status`, and by nothing else. Copy it before you turn telemetry off, because that deletes it here.
- **It waits here until it can go.** Without a network, or while the service is away, it stays in a file of the Space for up to 90 days and 32 MB. After that the oldest runs go first, then what people did, and the totals of days last. On a full disk nothing new is kept, and work goes on. A Session that you purge takes along what waits about it.
- **It has a key of its own.** The first time that something is sent, Sei registers a random number and the public half of a key that is used for nothing else. There is no account. A Space that you move or recover goes on under the same number with a new key, and the old key is no longer good. After more than 32 moves or recoveries without a connection in between, it begins again with a new number. A copy or a backup gets neither the number nor what waited.

What a version that sends it would share:

- **What a person did**, one line each: made a Space, project, Bot, Goal, Task or Session, checked a harness, paired a device, enabled a plugin, changed who leads a Task or what it belongs to, set a schedule, answered a suggestion or a question, and accepted or delivered work. A question says only its kind and yes, no or other.
- **Runs, by day**: for each run its outcome, attempts, time, tokens, harness, and family of models, such as `claude-opus`. What agents and programs do is in these and in the totals of the day only.
- **The health of Sei itself**: updates, a rollback, a recovery, and which kind of command failed with which kind of error.

Each has the version of Sei, the kind of system, the time, and random numbers in place of the Space, Goal, Task, Session and run. It has no text, name, path or real ID. [This file](../../crates/sei-store/src/sqlite/telemetry.json) lists each field with every value it can have. Sei drops an event that has anything else in it. A UTC day on which anything forbade it, even for a while, has no totals.

This has nothing to do with `[observe]`, which is your own monitoring, or with what the coding CLIs send to their makers.

### Going through a history again

`sei debug replay` reads the whole stored history of a Session and checks it: whether each event is unchanged and in its place, whether each tool result has its call, and whether each run ended as Sei's rules say it should. It writes nothing. The answer is one of three:

| Verdict | Meaning | Exit code |
|---|---|---|
| `same` | Everything is there and unchanged | `0` |
| `incomplete` | Some of it was purged or is missing. It says which stretch and why, and the rest still holds | `0` |
| `different` | Something was changed, or a run did not end as its history says | `1` |

It does not ask the model again, so it cannot tell you what a model would say today.

### Examples from finished work

`sei corpus export` writes two files to the folder: `<format>.jsonl` with one example per line, and `<format>.meta.json` with how many there are, what was left out and why. Only you can read them. It never writes over a file that is there.

| Format | One line is |
|---|---|
| `eval` | What was asked, and the answer that counted |
| `sft` | A whole conversation with its tool calls |
| `dpo` | From a [race](#races): the answer that was picked, and the first answer of one that was not |

Only Sessions that completed their Task are used. Work that somebody outside asked for, forks, and Sessions you purged something from are left out. Bots are never used. What the model thought is not in the files.

Sei replaces the secrets it knows and the path of your home folder. **Everything else is as it was said, including names, code and what files contained, so read the files before you give them to anybody.** They are copies: what you purge from Sei later stays in them.

## Files with a message

`--attach <file>` sends a text or an image along with a prompt. Repeat it for up to eight files, which may have 2.5 MB together once they are prepared as below. It works for `sei exec`, `sei -p`, `sei --bg`, `sei -c`, `sei -r`, `sei resume`, `sei session send` and `sei bot send`:

```bash
sei -c --attach shot.png --attach build.log "The button is cut off, and this is the build"
```

- **Images** (PNG, JPEG, WebP, GIF) become an upright still picture of at most 2000 pixels a side. Where and when it was taken, and everything else that the file holds besides the picture, is removed.
- **Text** may have up to 256 KB. Known secrets are removed first, as from a prompt.
- **Anything else** is refused. Put such a file into the project's folder and name it in the prompt.
- **Once more:** `--attach 'evt_…#0'` sends the first file of an earlier message again. `sei logs --positions` shows the ID of a message, and `sei session rewind` prints it for the message that it took back. A file whose message was purged is gone, and the new message is refused.

The files are kept with the message, and are purged with it. They cannot go with `--race`, `--btw` or `--ephemeral`, nor into a turn that already runs. OpenCode gets images only if it says that it takes them; otherwise the message is refused.

## Scripting, MCP & ACP

| Command | Description |
|---|---|
| `sei exec --project <project-id> [--harness codex\|claude\|pi\|opencode] [--model <model>] [--effort <effort>] [--pass-env <NAME>] "<prompt>"` | Delegate one turn, on Codex unless `--harness` picks another one, with the model that harness chooses unless `--model` names one, to a new Session of the project's coordinator, in the project's own checkout, or in a workspace with `--workspace <id>`. Without either, the Session [belongs to no project](#work-without-a-project). Prints the Session, the native session and turn IDs, its final message, the files it says it changed, and the files whose content Sei saw change in the checkout (unknown, not empty, when git cannot tell). The harness sees a minimal environment plus the variables you name with `--pass-env`, such as the credential its own configuration uses; each must be allowed for the project with `sei project env`, or the command exits `3` before anything runs. When the running daemon was started without one of them, the prompt is not sent and the command says so. The reply streams to stderr as it arrives; stdout carries only the final JSON. Values of the variables you pass are never shown or stored: Sei replaces them, and common API key formats, with `[REDACTED]`, even when they arrive split across chunks. Large command output is kept in the Space's blob store, with a preview in the history. Exits `3` when the harness asks for something you have not authorized, since nobody can approve it from here, and `130` when cancelled. Cancelling stops this turn only; it keeps the partial reply, marked partial, and records any command still running as unknown. When the reply came but a command or subagent the turn started still runs, `pending` in the result lists it, the command exits `1`, and the Session finishes when that work does. If the daemon is killed during a turn, the turn goes on for up to a minute, and the next `sei` command in that time starts a daemon that picks it up. After that, or if the Worker itself stops, Sei records that it lost sight of the turn and never runs it again. The same goes for a prompt the harness may have received without confirming it: the outcome is `unknown`, not failed. Claude Code runs with your own settings and the repository's `CLAUDE.md`; the repository's `.claude` settings, hooks and MCP servers are not loaded, and commands run in Claude Code's sandbox. OpenCode runs only in a [sandbox](#sandboxes). Pi has none of its own, so outside of one it runs only while you wait at a terminal: from a script, in the background or from another agent, the command exits `3` and Pi is not started. It can read, list, write and edit files in the workspace, and each of these goes through Sei; it cannot run commands, and trying to, or naming a path outside the workspace, ends the turn with `3`. Your Pi providers and models are used; your and the repository's Pi extensions, skills and MCP servers are not loaded. When the command started the daemon, it returns only after that daemon and everything it ran have exited, also when you interrupt it; if it cannot confirm that, it prints the result and exits non-zero. With `CI` set in the environment, the command refuses to use a daemon that is already running, before it sends anything: give each job its own empty directory with `--home` or `SEI_HOME`. If the job runner kills the command outright, the runner must clean up the job's processes. Choosing a Bot with `--bot` and defaulting to the current directory's project are planned |
| `sei exec --ephemeral [--agent <bot> \| --project <project-id>] "<question>"` | Ask a Bot in private, as `sei bot send --ephemeral` does: the one you name, the coordinator of that project, or `@sei` |
| `sei exec --verify "<command>" [--repair-attempts <N>] ...` | After the turn completes, run your check in the workspace and exit `0` only if it passes. The result lists each run with its status: `passed`, `failed`, `timed_out` (after 10 minutes), `cancelled` or `unverified`. By default a failure is only reported. With `--repair-attempts` (at most 3), Sei gives the redacted output of a failed check back to the same Session and runs the same check again; it stops at the limit, when you cancel, or when an approval the turn needs was withdrawn. Sei freezes the check before the turn: if the agent changes or deletes a script the command runs, a Makefile, justfile or `package.json` script it uses, or a test file that already existed, the check is not run and the result is `unverified`. New test files are fine. Tests written inside source files and test-runner configuration are not frozen, so review changes to those yourself. If work the turn started is still running, the check is not run and the result is `unverified`. The check gets a minimal environment without the variables passed with `--pass-env`. Also works with `sei -p` and `sei --bg`; `--bg` and `--no-wait` still return on acceptance, and the check's result is in the Session's history |
| `sei exec --no-wait ...` | Same as `sei exec`, but return once the turn is durably accepted, printing its Session. The turn goes on after the command exits and keeps the daemon running until it settles |
| `sei tasks create --project <project-id> [--objective "<text>"] [--done-when "<text>"] [--verify "<command>" [--repair-attempts <N>]] [--parent <task-id>] [--goal <goal-id>] [--depends-on <task-id>] [--budget-usd <USD>] [--budget-tokens <N>] [--no-review] [--notify] [--draft] "<title>"` | Add a Task. Nothing runs yet. The model gets the title, the objective and when it is done; the check works as for `sei exec --verify`. Known secrets are replaced before the text is stored. `--parent` makes it a part of another Task, which from then on only groups its parts; a part has the Goal of its parent. `--draft` only proposes the Task: it cannot run until you approve it. `--no-review` lets the Task close by itself once a run, with its check, is completed; `--notify` then shows a card about it. A budget holds for all turns of the Task together. `--kind goal` adds a Goal, which groups Tasks and never runs itself; its budget is for all of its Tasks |
| `sei tasks create --project <project-id> --kind check --goal <goal-id> [--objective "<what to look for>"] [--read <credential>:/<path>]... "<title>"` | Add a check to a Goal. It delivers nothing and takes no place among the open Tasks. `sei tasks schedule` sets its times, or the events that it follows, and `sei tasks run <check-id>` has somebody look now. Without `--read` the project's Bot looks at the Goal's Tasks and suggests what is missing. With `--read` Sei reads exactly these addresses, which the project must be allowed with `sei project outbound --allow svc:<credential>:/<path>`; [others may write there](../guide/triggers.md#when-a-check-reads-what-others-write). One look is taken at a time, and all that comes up during it makes one more |
| `sei tasks allow <check-id> (--days <N> \| --off)` | Let what a check suggests from now on start without asking you, for 90 days at most and always in a sandbox. What waits for you already still does. Changing when the check looks ends this, except from one time of day to another on the same days. Only a person can do this |
| `sei tasks allow <goal-id> --days <N> [--project <project-id>]... [--on <harness>[:<model>]]... [--max-open <N>]`, `sei tasks allow <goal-id> --off` | Let the Bot that leads a Goal [begin what the Goal needs](../guide/feed-and-tasks.md#let-a-bot-begin-what-a-goal-needs) without asking you, for 90 days at most and always in a sandbox. The Goal needs a budget, or one above it does. Without `--project` it holds for all projects of the Bot, without `--on` for what the Bot runs on now, and only for [where that sends your code now](#where-work-that-starts-by-itself-may-go). `--max-open` is how many of these may be open at once, by default as many as the Goal may have. Saying it again replaces what you said before. `sei tasks board` shows it. Only a person can do this |
| `sei tasks resume <id>` | Let something go on that Sei held back by itself: a check that [suggests nothing more, or asks about each suggestion again](../guide/triggers.md#how-a-check-does-over-time), a suggestion that was set aside because nobody answered it, or a schedule that was stopped. Only a person can do this |
| `sei tasks follow <id> on\|off` | Whether the agent of the Task goes on by itself with [a pull request that it opened](../guide/feed-and-tasks.md#pull-requests-that-agents-open). It counts at once, also for one that is open already. Only a person can do this |
| `sei tasks end <goal-id>` | Begin nothing new for a Goal: no check, no suggestion, and no next time of a schedule. What you approved is still carried out, also in parts |
| `sei tasks board [--kind all\|task\|goal] [--json]` | List Tasks and Goals, newest first, with how the last run of each ended, when it runs next by itself and what counts against its budget; for a check, what its last look came to; and for a Task, where its pull requests are. `check` in `--json` holds the details |
| `sei tasks origin <id> [--json]` | Show [what a Task or a Goal goes back to](../guide/feed-and-tasks.md#what-a-task-goes-back-to). With the ID of a message, as `sei logs --positions` shows it, list the Tasks and Goals that go back to that message |
| `sei tasks run <task-id> [--workspace <id> \| --on <task-id>] [--harness <name>] [--model <model>] [--effort <effort>] [--pass-env <NAME>] [--no-wait]` | Run a Task once and wait for it, as `sei exec` does. The first run creates the Task's Session, in the project's own checkout unless `--workspace` names another. `--on` gives it a checkout of its own that starts from what that completed Task left, although it was not delivered yet; that Task then has to be delivered first. Every later run uses that Session and workspace, also on another harness, which is told what the Session knows. A Task has one run at a time. Sei refuses, and says why, while the Task is split up, closed, taken over by somebody, waiting for an answer or for another Task, or while it is not known what an action towards the outside did. While a run is under way the Session takes no other prompt; `sei session send --urgency steer` still guides it. Exits `0` only when the run is `completed`, which includes its check. When the account's usage limit stops it and the harness said when that is over, the run rests until then and goes on by itself in the same native session; the command exits `1` and says until when. It gives up after three such tries in a row that got nothing done. A resting run keeps the daemon up and survives its restart, and `sei stop <session-id>` ends it. In a CI job, which has to leave nothing behind, it is ended at once. When Codex or Claude Code asks for something you have not authorized, the run stops there and waits for your answer: the command exits `3` and names the gate. Nothing has to stay up for that, and it also waits across restarts. The run fails instead when what was asked for cannot be shown to you in full, as with a file change in Codex, or holds a known secret |
| `sei gate list [--pending] [--json]`, `sei gate inspect <gate-id>` | List what waited for your answer, newest first, or show one with everything that would be allowed |
| `sei gate approve <gate-id> [--note "<text>"]` | Allow exactly what was asked for, once, and let the same run go on in the background, in the same native session. It is the harness that acts, and only if it asks for the very same thing again in its next turn; anything else opens another gate. When the gate is a question of the harness, the note is the answer and is required: the run goes on with it as its next prompt. A question that asks for a secret cannot be answered, because an answer is stored. Sei first checks again that the run may go on, for example that the Task was not changed or closed; if not, it says why and the gate stays open. The model gets the note |
| `sei gate deny <gate-id> [--reason "<text>"]` | Refuse it, which ends the run as `failed`. A gate is answered once: a later answer is refused, and `sei stop <session-id>` closes it too |
| `sei tasks schedule <task-id> (--cron "<expression>" \| --every <time> \| --at <time> \| --on <channel-id> [--event <kind>,...] [--match <path>=<value>]...) [--timezone <zone>] [--workspace <id>] [--harness <name>] [--model <model>] [--pass-env <NAME>]`, `sei tasks schedule <task-id> --off` | Have a Task run by itself: at the times of a five-field crontab, again and again after some time such as `30m` or `12h`, once, such as `2026-12-24T21:00`, or whenever something [happened outside](#events). `--event` and `--match` say what counts; without them everything does. Times are in the time zone of the Space unless you name another, and follow its daylight saving time. All runs use the Task's one Session, as with `sei tasks run`, and nothing is approved beforehand: a run that needs an answer waits for it. A Task that repeats stays open and does not ask you to accept each run; its place in the Goal is free between runs. When the machine slept or Sei was not running, one run makes up for all that was missed, if the last time was no more than ten minutes ago. Otherwise nothing runs, and `sei feed` and `sei tasks board` say what was missed. The same holds while the Task still runs, is taken over, stopped or out of budget: that time is left out, never queued. Only a person can do this, not an agent |
| `sei tasks run <task-id> --fresh-context "<why>"` | Run it again with a model that starts over: it gets the Task and nothing from earlier runs, in a new native session, and cannot look earlier turns up. Files stay as they are, and `sei logs` still shows everything |
| `sei tasks run <task-id> --reviewed` | Needed once when nobody saw how the last run ended (`faulted`), for example because the machine went down. Check what it left behind first: Sei does not repeat anything by itself |
| `sei run retry <run-id> [--pass-env <NAME>] [--no-wait]` | Try the last run of a Task again if it `failed`, as the next attempt of that same run: with the Task, the check and the harness as they were when it started, in the same Session. What it spent still counts. Changes to the Task since then are left out; use `sei tasks run` for a new run with the Task as it is now. Refused for a run that was `completed`, `cancelled` or `faulted`, once a later run was started, after its input was purged, and for every reason that `sei tasks run` is refused |
| `sei run list [--task <task-id>] [--json]`, `sei run show <run-id>` | List runs, newest first, or show one: the Task as it was when the run started, its attempts, its steps, and whether it was `completed`, `failed`, `cancelled` or `faulted`. A step is one turn, or one repair after a failed check. Each is stored before it is carried out, so after a crash the daemon goes on with one that was not sent yet and never sends one twice. A step during which the daemon died five times without getting further is given up as `faulted` with the reason `restart_limit` |
| `sei -p --project <project-id> "<prompt>"` | Run one turn and print its final answer. `--output-format json` prints one JSON object with the Session and outcome; `stream-json` prints one event per line and the outcome last. Exit codes are the same for a terminal, a pipe and JSON: `0` completed, `1` failed, `3` [an approval nobody could give here](#what-a-turn-may-do-without-asking), `6` a used-up budget or a model that took too long twice in a row, `130` cancelled. Live text goes to stderr in text mode. After `-p`, every word is part of the prompt, even one that names a command |
| `sei --bg --project <project-id> "<prompt>"` | Accept the turn and print its Session ID; the work goes on after the terminal closes. `--json` prints the acceptance as one object. A lost reply is retried with the same key, so the work is never submitted twice |
| `sei -c [-p] "<prompt>"` | Continue the conversation you last started, resumed or attached from this directory. Background events never change it. From a directory with none, it exits `2` without sending anything |
| `sei -r <session-id\|name> [-p] "<prompt>"` · `sei resume <session-id> "<prompt>" [--harness <name>] [--model <model>] [--effort <effort>] [--rebuild]` | Continue a Session with another prompt, on the harness and model it is on. `--harness` or `--model` moves this prompt and later ones to another, as with `sei session switch`. The harness stays loaded between turns and is released after 30 idle minutes, which changes nothing in the Session; the next prompt then resumes the native session. Whatever its commands left running then ends too, also a helper that moved to a session of its own, as a password manager's does. On macOS, a program of the system that did so stays. The prompt is sent only after the harness confirms the native session resumed; for Codex and Pi, also that it still holds this Session's last turn. When it cannot, nothing is sent and the history records why. If the harness could not be reached, the native session is kept: fix the cause and resume again. If it no longer has the native session, `--rebuild` goes on in a new one that starts from the end of the stored history: as much as a quarter of the model's context window can hold, or 32 KiB while its size is unknown; everything else the harness knew is lost. Until you ask for that, the Session keeps its history and sends nothing. A name must match exactly one Session; when several share it, the command lists them and exits `2`. Without a prompt, `-r` and `-c` follow the Session instead |
| `sei attach <session-id\|name>` | Follow a Session: its history, then its running turn live, until the turn settles. Several terminals can follow at once. Ctrl+C detaches; the turn goes on |
| `sei logs <session-id\|name> [--follow \| --positions]` | Print a Session's history, including a reply that was cut short. Under each of your messages to a Bot stands [what came of it](../guide/feed-and-tasks.md#what-a-task-goes-back-to). `--follow` keeps following the running turn. `--positions` lists every stored step with its position and ID instead; you can fork or rewind to the ones marked with `*`. Archived history reads the same, except that a fork is the only way back into it. Where archived history was purged, `[part of the history was purged here]` stands in its place |
| `sei stop <session-id> [--turn <turn-id>]` | Stop the running turn of exactly this Session, with the commands it left in the background, and wait until it is settled. Between turns, it stops commands and subagents the harness left running, which otherwise keep it loaded, and records their results as unknown. Only a full Session ID is accepted; a name exits `2` and stops nothing. With `--turn`, it stops only that turn: if another one runs by then, nothing is stopped or paused |
| `sei session send <session-id\|name> "<input>" [--urgency queued\|steer] [--turn <turn-id>] [--pass-env <NAME>] [--shown <id>@<version>,…] [--json]` | Queue an input for an existing Session and print its queue ID. It opens its own turn once everything before it has ended, or at once when the Session is free, and the daemon stays up until it has run. The same words sent twice are two inputs. The text waits in the Space's database, so known secrets are removed first and the harness gets it without them; the command says when that happens. Variables are named when you send, and their approval is checked again before the turn starts. `--shown` tells a Bot [which list you were looking at](../guide/feed-and-tasks.md#point-at-something-in-a-list). Not available for Pi, which needs you at a terminal |
| `sei session send <session-id\|name> --btw ["<question>"] [--harness codex\|claude] [--model <model>]` | Ask about a Session without telling it. It goes on as it was, nothing is added to its history, and your question and the answer are not stored. It also works on one that is over or archived, and starts none of them again. The answer comes from the newest part of the Session's history, with the end of each tool's output, by a model that has no tools and at most 5 minutes; it is told to say so when something is not recorded. What it used counts for the Session. Pi and OpenCode cannot leave out their own tools, so a Session on one of them needs `--harness`, unless its Bot runs on Codex or Claude Code |
| `sei session continue <session\|task-id> "<what>" [--title <text>] [--goal <goal-id>] [--done-when <text>] [--verify <command>] [--new-session\|--same-session] [--harness <name>] [--model <model>] [--effort <effort>] [--dry-run] [--no-wait]` | Have [something new](../guide/feed-and-tasks.md#go-on-after-work-is-done) done that goes on from a Task that is done. It is a Task of its own, in the same Session if both work towards one Goal, that Session is still cheap to go on with and nothing else speaks against it, and otherwise in a new one; it says which and why. `--same-session` takes the old one also if it is not cheap any more. `--dry-run` only shows that, with `--json` as JSON |
| `sei session send … --urgency steer [--turn <turn-id>]` | Add an input to the turn that runs now. Its tools go on, and inputs that wait stay where they are. Only Codex can take input during a turn; for other harnesses, when no turn runs, or when `--turn` names one that is over, the command exits `1` and nothing is sent. It never answers an approval: while one is open, it waits. It is for this turn only. If the turn ends first, the input stays as a draft in `sei session queue list`: it holds nothing up, and nothing sends it but `sei session queue send` |
| `sei session switch <session-id\|name> --harness <name> [--model <model>] [--effort <effort>] [--now]` | Choose what the Session's next inputs run on. A turn that runs now, and inputs that already wait, keep theirs. `--now` also stops the running turn, as `sei stop` does, which pauses what waits. A Task then goes on at once in another run on the new harness, with the same variables, unless something that the stopped turn did outside is not known yet. If the new harness could not run, nothing changes and nothing is stopped. With its first input it gets what it has not seen of the conversation: your messages and the replies, newest first within the limit described under `sei resume`, marked as background. It is told what was left out, and never gets private reasoning, system text, tool output, or an input nobody saw the end of. A harness the Session was on before goes on in its own native session and gets only what it missed, if it is the same account and that native session is unchanged; otherwise a new native session takes its place. Codex set up with an API key or its own endpoint names no account, so it always gets a new native session. An input that starts with a slash command is sent as it is, and what is missing goes with the next one. If nothing could be sent, the Session stays where it was. You can switch the Session of a Task that a Bot leads without taking it over: the Bot stays in charge, and does not change your choice |
| `sei session move <session-id> --worker <name>\|local` | Have a Session at rest go on on [another machine](../multi-machine/overview.md#running-work-there), or on this one, with everything in its files. A folder of yours stays as it is, and the Session goes on in a copy. Prints the workspace and where the Space has its files. If the machine does not get them, nothing changes |
| `sei session fork <session-id\|name> --at-seq <N> [--code] [--json]` | Start a new Session that has this one's history up to position `N`, and print its ID. The source, its running turn, its queue and its Task stay as they are, and no Run is started. `--code` also puts the code as it was at that point into a new worktree, with uncommitted work still uncommitted; it needs a single Git repository and a snapshot of exactly that point, or nothing is created. Without it, both Sessions work on the same files. Tools that had started without a result at that point are named, because they may have taken effect, and the new Session is told too. To fork from the end and send a prompt in one step, use `sei -c --fork-session "<prompt>"` or `sei -r <session-id> --fork-session "<prompt>"` |
| `sei session rewind <session-id\|name> (--at-seq <N> \| --undo) --target chat\|code\|both [--yes] [--json]` | Take a Session back to position `N`. It first shows which messages leave and which snapshot the code goes back to, and asks; without a terminal nothing happens unless you pass `--yes`. Nothing is deleted: `--undo` returns to where the Session was before its last rewind, and `sei session status` lists every fork and rewind. What tools did outside, such as a push or a message, is not undone. The Session must be at rest, so stop a running turn first. After `chat` or `both`, waiting inputs are paused, the harness starts a new native session from what is kept, and the first message that left is printed so you can change it and send it again. `code` leaves the conversation alone. If the files changed outside Sei, `both` changes nothing, and `code` restores into a separate directory. A point in an earlier Run or Task, or before a context reset, can only be forked |
| `sei session purge <session-id> [--shared] [--allow [--vendor-transcripts] \| --grant <permission-id>]` | Empty everything a Session wrote itself for good, archived or not. The steps are those of `sei diary erase-event`. What forks of it still read stays, unless you add `--shared`. Only a full Session ID is accepted. Refused while a Session that can read it is working |
| `sei session export-native <session-id\|name> --to claude\|codex\|pi [--dry-run] [--out <file>] [--json]` | Write a Session as a new session file of another CLI, and print its path. That CLI can then resume it, with the command that is shown. The file holds the messages, the summaries and the tool calls with their results, and never private reasoning, system text, erased text or an input that was taken back or whose end nobody saw. What is left out or changed is listed by kind and count. `--dry-run` only shows that list. An existing file is never replaced, and only CLI versions that were tested with these files are accepted. The file is a separate copy: a later purge in Sei does not reach it |
| `sei session import-native <file> --from claude\|codex\|pi (--project <project-id> \| --workspace <workspace-id>) [--bot <bot-id>] [--json]` | Take over another CLI's session file as a new Session, and print its ID. The file is only read, and known secrets are removed. Nothing in it is run, approved or answered; your next input starts a new native session that is told what was said before. A damaged or oversized file, one that continues in another file, or a session that Sei already runs is refused as a whole. What is left out or changed is listed by kind and count |
| `sei session link <session-id> [<session-id>]`, `sei session unlink <session-id> <session-id>` | Let the agents of two Sessions send each other messages of up to 8 KB, or end that. With one ID it lists what that Session is linked to. A message is marked as not from you, waits in line like any other input, and gives no permission. Only a Session in a [sandbox](#sandboxes) gets messages; one outside of it can only send. Neither can read the other's history or files. A turn that a message started can answer its sender once and send nothing else, so they cannot keep each other busy. A Session that you took over, or whose queue is paused, gets none |
| `sei session takeover <session-id\|name\|task-id> [--json]` | Take the Task of a Session over from its Bot. A turn under way goes on to its end. After that nothing starts for the Task except what you send to its Session yourself; other Tasks go on. To look at a Session or to write to it does not take it over. It stays yours across restarts and shows on every device, and after 30 minutes without a turn a card reminds you |
| `sei session hand-back <session-id\|name\|task-id> [--json]` | Give it back once no turn of it runs. Its Bot is woken, unless it is paused, and has to read what was said in the Session meanwhile before it does anything else. Then it tells you what came of it, or has the Task go on, which it can only do for a Task in a [sandbox](#sandboxes). A Task without a Bot is simply free to run again. An answer to a takeover that is over changes nothing |
| `sei session status <session-id\|name> [--json]` | Show the running turn, the tool calls that run now and since when, the last thing in its history and when, its inputs, and the harness and model of the next ones, and how much of the model's context window the native session takes up. For an input added to a turn, it tells apart: waiting, handed over, in the turn's input, not taken, and unknown. "Handed over" does not mean that the model has read it. After "in the turn's input" comes the next thing the agent did, which does not prove that it followed you. An input that was refused, or whose receipt is unknown, is not sent again |
| `sei session queue list <session-id\|name> [--item <queue-id> [--wait]] [--json]` | Show the inputs that wait, run or need a review. Whether the harness received an input and how its turn ended are shown separately. With `--wait`, return once that input's own turn has ended, whatever is behind it: `0` if it succeeded, `1` if it failed, was paused or taken back, or needs a review. Ctrl+C ends only the wait |
| `sei session queue recall <queue-id>` | Take back an input that was not sent yet and print its text. Once it was sent, the command exits `1` and the turn goes on |
| `sei session queue move <queue-id> [--before <queue-id>]` · `queue jump <queue-id>` | Put a waiting input before another one, last, or first |
| `sei session queue steer <queue-id> [--turn <turn-id>]` | Give an input that waits to the turn that runs now, as with `--urgency steer`. It stays the same input, with its queue ID, sender and place, and is sent once. When no turn runs, the named turn is over, the input is paused or the harness takes no input during a turn, the command exits `1` and the input goes on waiting. If the turn ends before it took the input, that stays as a draft |
| `sei session queue send <queue-id>` | Send such a draft as a message of its own, after what waits already |
| `sei session queue resume <session-id\|name> [--reviewed <queue-id>] [--discard]` | Let paused inputs go on. A stop, a failed turn, a withdrawn approval or a lost connection pauses everything that waits, and nothing you type later goes past it. If nobody saw how an input ended, check what it left behind and name it with `--reviewed`; Sei records that you looked and never sends it again. `--discard` takes every waiting input back instead |
| `sei acp [--agent <bot>]` | Let an editor talk to a Bot over the Agent Client Protocol (ACP), to `@sei` unless you name another. The editor starts this command itself. It is the same conversation as everywhere else: the editor can load all of it, and closing the editor stops nothing. Work that the Bot suggests waits for your answer in Sei. [How to set it up](../plugins/overview.md#talk-to-a-bot-from-your-editor) |
| `sei mcp serve` | Let another program on this machine suggest Tasks over the Model Context Protocol (MCP). The program starts this command itself and gets three tools: list the projects, submit a Task, and ask how far a Task is that it submitted. A submitted Task is a draft until you approve it in `sei feed`. [How to set it up](../plugins/overview.md#let-other-programs-suggest-tasks) |
