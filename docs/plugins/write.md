# Write a Plugin

A plugin is a folder with a `plugin.json` and a program. The program can be a script or a binary, in any language. Sei starts it for one question, and it answers in one line of JSON.

## A first plugin

`words/plugin.json`:

```json
{
  "sei_plugin": "1.0",
  "id": "example/words",
  "version": "1.0.0",
  "source": "https://example.com/words",
  "about": "Counts words",
  "run": { "any": "words.py" },
  "files": ["words.py"],
  "provides": {
    "text.count": {
      "version": 1,
      "about": "Say how many words a text has",
      "effect": "read",
      "input": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] },
      "output": { "type": "object", "properties": { "words": { "type": "integer" } }, "required": ["words"] }
    }
  }
}
```

`words/words.py`, which must be executable:

```python
#!/usr/bin/env python3
import json, sys

call = json.loads(sys.stdin.readline())["call"]
print(json.dumps({"done": {"output": {"words": len(call["input"]["text"].split())}}}))
```

Make the package, look at it and try it:

```sh
sei plugin pack words
sei plugin inspect example-words-1.0.0.sei-plugin
sei plugin install example-words-1.0.0.sei-plugin --project <project-id> --approve <digest>
sei plugin bind <plugin-id> text.count
sei plugin call text.count --project <project-id> --input '{"text": "one two"}'
```

## What `plugin.json` says

| Member | Meaning |
|---|---|
| `sei_plugin` | The version of this contract, `1.0`. Another first number is refused |
| `id`, `version`, `source`, `about` | What it is, for its user. `id` stays the same for all versions, and `source` is where you publish it |
| `run` | The program for each system, such as `linux-x86_64` or `macos-aarch64`. `any` is for a script |
| `files` | Everything in the package. A file that is not named here is not packed |
| `access` | `["project.files"]` to read the files of the project |
| `provides` | What others can ask for. `effect` is `read` if it changes nothing, else `write`. `input` and `output` are JSON Schemas; `pack` refuses a keyword that Sei does not check |
| `needs` | What it asks other plugins for, with the version: `{"text.count": 1}` |
| `workflows` | [Work that it carries on](#work-that-goes-on) |
| `hooks` | [What leaves the project, before or after it does](#look-at-what-leaves) |
| `requests` | [What Sei sends for it to a service outside](#send-something-to-a-service) |
| `harnesses` | [Coding agents that it makes known to Sei](#a-coding-agent) |
| `keeps` | [What it keeps for itself](#keep-something) |
| `panels` | [What it shows to the user](#show-something) |
| `requires` | Members of this file without which it must not run. A Sei that does not know one refuses the plugin |

Raise the `version` of a capability when a question or an answer that was right before no longer is.

## What the program and Sei say

One JSON object in each line, on standard input and output. Standard error is for you.

| Sei says | The program says |
|---|---|
| `{"call": {"capability", "version", "input", "plugin", "project"}}` | `{"done": {"output": …}}` or `{"failed": {"why": "…"}}`, and then it ends |
| `{"answer": {"id", "output"}}` or `{"refused": {"id", "why"}}` | `{"ask": {"id", "capability", "version", "input"}}`, with a new `id` each time |
| The same two | `{"send": {"id", "name", "input"}}`, to have [one of your requests](#send-something-to-a-service) sent |
| The same two | `{"keep": {"id", "key"}}`, to read [what you kept](#keep-something), or with `revision` and `value` to change it |

- `plugin` is the folder with your files, and `project` the one with the files of the project, if you may read it. Both are read-only. `/tmp` is yours for this one call.
- There is no network and no other program to start. The user chooses who answers what you `ask`.
- Files that you write are gone after the call. A call can end at any time, and it is never made twice.
- A line has at most 4 MB. Members that you do not know can be added, so pass over them.

In Rust, `sei_plugin::serve` does all of this. Get it with `cargo add sei-plugin`. You need Rust 1.89 or newer.

## Work that goes on

A workflow answers one question: what comes next?

```json
"workflows": {
  "ci.triage": { "version": 1, "about": "Fixes what failed in CI", "once_for": "check_run.head_sha" }
}
```

`once_for` is the place in an event that says what it is about. There is one piece of work for each value.

The program gets a `call` with the name of the workflow, and this as its `input`:

- `state`: what it said last, or `null`.
- `why`, one of:
  - `{"began": <event>}` or `{"event": <event>}`, where an event has `kind`, `thread`, `sender`, `at` and `body`
  - `"late"`, when nothing came in time
  - `{"task": {"state": "delivered" | "accepted" | "cancelled" | "failed", "said": "…"}}`
  - `{"request": {"operation", "state", "why", "answer"}}`, [what became of your request](#send-something-to-a-service)
  - `{"refused": "…"}`, when Sei did not do what the last step said. The state is the one from before that step

Its `output` has the new `state`, at most 64 KB, and exactly one of these:

| Step | What Sei does |
|---|---|
| `"wait": {"on": ["check_run.completed"], "match": {"check_run.head_sha": "…"}, "hours": 24}` | Wait for such an event from the same channel, at most 90 days |
| `"task": {"title", "objective", "done_when", "harness"}` | Have an agent do this. There is one Task for each piece of work |
| `"again": {"say", "harness"}` | Have the same Task go on, with this added |
| `"request": {"name", "input"}` | [Send this](#send-something-to-a-service), and go on when it is known what became of it |
| `"done": "…"` | End it, with a last word for the user |

A step can be asked for twice, and only one answer counts. So only decide in it, and do nothing.

Raise the `version` of a workflow when it can no longer read the `state` that an earlier package kept. Work that is under way then stays with the earlier package.

## Look at what leaves

A hook is asked before something leaves the project, or told after it did.

```json
"hooks": {
  "release.freeze": { "version": 1, "about": "No deliveries on a Friday", "does": "veto", "on": ["deliver"] },
  "release.log": { "version": 1, "about": "Counts what was delivered", "does": "observe", "on": ["deliver", "push"] }
}
```

The program gets a `call` with the name of the hook, and this as its `input`:

- `act`: one of those in `on`.
- `id`: the same before and after.
- `what`: all that is about to happen, and exactly that:
  - `deliver`: `task_id`, `title`, `to` (the branch), `from`, `commit`, `files`
  - `push`: `session_id`, `to` (the repository), `branch`, `from`, `commit`
  - `reply`: `channel`, `kind`, `to` (the thread), and `parts` with the whole text
  - `request`: `plugin`, `request`, `to` (the method and the address), `headers`, `body`
- `became`, only with `observe`: `done`, `failed`, or `unknown` if nobody can say.

A `veto` hook has 60 seconds to give one of two `output`s: `{"ok": true}` or `{"refuse": "why"}`. Anything else stops what was about to happen, just as a refusal does. A hook cannot change what is done, and it cannot allow what the user still has to approve.

The output of an `observe` hook is not used, and nobody waits for it. If too many are waiting, it is not told.

## Send something to a service

Your program has no network. Instead, `plugin.json` says what Sei can send for it, and the user allows each with a credential of theirs:

```json
"requests": {
  "build": {
    "version": 1, "about": "Starts a build", "method": "POST",
    "url": "https://ci.example.com/v1/{project}/builds",
    "headers": { "idempotency-key": "{operation}" },
    "input": { "type": "object", "additionalProperties": false, "required": ["project", "branch"],
      "properties": { "project": { "type": "string" }, "branch": { "type": "string" } } },
    "body": { "ref": "refs/heads/{branch}" },
    "answer": { "id": "build.id" },
    "look": { "url": "https://ci.example.com/v1/{project}/builds?key={operation}", "list": "builds", "key": "idempotency_key" }
  }
}
```

- `{branch}` becomes what the `input` says there. In `body`, a text that is nothing but such a place becomes the value itself, or is left out if there is none. `{operation}` is an ID that Sei makes for this one request.
- `method` is `POST`, `PUT`, `PATCH` or `DELETE`. The host is fixed, and `url` starts with `https://`.
- The user sees all of this before they approve the plugin. So the input has to name all that it takes, and two requests that could turn out the same are refused.
- `answer` names what you learn from the answer, and where it is. Only texts of up to 1000 characters, numbers and booleans are passed on. The rest is thrown away.
- `look` says how to find out later whether it arrived: a page that lists what there is, where `list` is on that page, and where in each entry your `{operation}` is repeated, as `key`. Always add it if the service can do this.

Ask for one as a [step of a workflow](#work-that-goes-on), or with `send` during a call whose `effect` is `write`. You then get:

- `operation`: the ID.
- `state`: `done`, `failed` if the service said no, `refused` if Sei did not send it after all, or `unknown` if nobody can say. For `send` that includes an answer that did not come. A workflow goes on only when it is known.
- `answer`, and `why` if it is not `done`.

What Sei does not send at all, it refuses with the reason. It sends each request once and never again, so do not ask for another one because of `unknown`. Until that is settled, Sei refuses more of the same kind anyway.

## Keep something

```json
"keeps": { "version": 1, "about": "How far it read the list of issues" }
```

Each thing has a key, a value and a revision:

| The program says | `output` of the answer |
|---|---|
| `{"keep": {"id": 1, "key": "cursor"}}` | `{"value": …, "revision": 7}`, or `{"value": null, "revision": 0}` if there is nothing |
| `{"keep": {"id": 2, "key": "cursor", "revision": 7, "value": …}}` | `{"revision": 8}` |
| `{"keep": {"id": 3, "key": "cursor", "revision": 8, "value": null}}` | `{"revision": 0}`. It is deleted |

- **Two calls at once:** a change counts only for the revision that you name. If another call was faster, you get `refused`. Read again, and decide anew.
- **Limits:** 1000 keys, 64 KB for each value and 4 MB in all.
- **Who can change it:** each step of a workflow and each hook, and a call whose `effect` is `write`. All can read it.
- **`version`:** raise it when you can no longer read what an earlier package kept. The new one then starts with nothing.
- **It is no proof:** the user can delete it. Do not count on it to know whether something was sent. [Sei knows that](#send-something-to-a-service).

## Show something

A panel is what the user sees of your plugin, in the command line and in every application. You say what is in it, and each client draws that in its own way. There is no HTML and no script.

```json
"panels": {
  "ci.board": { "version": 1, "about": "The last builds" }
}
```

When the user opens it, the program gets a `call` with the name of the panel and an empty `input`. It can read, but change nothing. Its `output`:

```json
{
  "summary": "1 of 3 builds failed",
  "revision": "build-812",
  "body": [
    { "kind": "facts", "facts": [["Branch", "main"], ["Failed", "test-linux"]] },
    { "kind": "field", "name": "branch", "label": "Branch", "takes": "text", "value": "main" },
    { "kind": "button", "label": "Build again", "does": "ci.build", "with": ["branch"] }
  ]
}
```

| `kind` | Members |
|---|---|
| `text` | `text`, and `tone` if you want: `good`, `warn` or `bad` |
| `facts` | `facts`: a list of names and what they are |
| `list` | `items`, each with `title`, and `detail` and `tone` if you want |
| `field` | `name`, `label`, `takes`, `value`. `takes` is `text`, `switch`, or `choice` with `options` |
| `button` | `label`, `does`, `input`, `with`. `does` is something in your `provides`. It gets `input`, and the fields that `with` names |
| `group` | `title` and `body` |

- **`summary` has to say all that matters.** A client that does not know a `kind` in the panel shows the summary and nothing else.
- **`revision`** is what the buttons are about, such as the ID of the last build. Before a button does anything, Sei asks for the panel again. If the revision or the button is different, nothing is done and the user looks again. Without `revision`, any change counts.
- **A button works once,** for 10 minutes, on the device that showed it. A new version of the plugin ends it.
- **It is no approval.** A button does what your plugin may do anyway. It cannot answer a question of Sei, and Sei still asks where it always does.
- **Limits:** 200 parts, 50 buttons, 256 KB, and 60 seconds for the answer.

## A coding agent

A plugin can have Sei work with a coding agent that it does not know, or your own one. The user installs the program of that agent; it is not part of the package.

```json
"harnesses": {
  "acme": {
    "version": 1,
    "about": "Acme's coding agent",
    "speaks": "acp",
    "command": "acme",
    "args": ["--acp", "--model", "{model}"],
    "env": { "ACME_BASE_URL": "{url}", "ACME_API_KEY": "{key}" },
    "models": ["messages"]
  }
}
```

- `speaks`: `acp` for the [Agent Client Protocol](https://agentclientprotocol.com), version 1, on standard input and output. For any other protocol see [below](#a-protocol-of-its-own).
- `command`: the name of the program, as in a shell. `args` and `env` are what it gets. Sei fills in these:

| | |
|---|---|
| `{model}` | The model that the user chose |
| `{url}`, `{key}` | Where the agent asks the model, and with what. The key is good for that only, and only while the Session has a turn. Sei puts the real one in its place |
| `{api}` | What is at `{url}`: `messages` for `{url}/v1/messages`, or `responses` for `{url}/responses` |
| `{port}` | A port of this machine that is free, for an agent whose parts talk to each other |

- `models`: which of the two it can use.
- `version`: goes up when the agent cannot go on with conversations that it began before.

Such an agent works only in a [sandbox](../cli/commands.md#sandboxes). Have it do all that it may there without a question. When it does ask, Sei says yes, because nothing gets out.

What you write here is not taken on trust. Before the agent gets any work, the user has Sei try it out:

```sh
sei provider check plugin/acme --project <project-id>
```

Sei plays the model for this, so it takes a moment and costs nothing. The agent has to:

1. run a command that the model asks for, and pass on the last answer
2. stay in its sandbox
3. go on with a conversation in a new process, and still know what was said
4. not do what it was refused, if it asks
5. stop when it is told to, with everything that it started
6. not call a turn done when the model never answered

A program that does one thing and ends fails the third, so it gets no work.

### A protocol of its own

With `"speaks": "own"`, the program of your plugin stands between Sei and the agent and translates. Sei starts both. Your program reads and writes one JSON object per line:

| Line | Meaning |
|---|---|
| `{"sei": {...}}` | A message of the Agent Client Protocol. Your program has the part of the agent |
| `{"engine": "..."}` | One line that the agent wrote, or is to read |

Your program runs as all plugins do: apart, without a network, and without the files of the work. The agent runs in the sandbox of the work. The agent has to talk in lines of text on its standard input and output.

Pass on what the agent says, and nothing that it did not say. Sei tries it out in the same way as one that speaks the protocol itself. The folder [`crates/sei-plugin/examples/tiny`](../../crates/sei-plugin/examples/tiny) has a whole example. For Rust, the crate `sei-plugin` has the line as `harness::Line`.

## Sign it

`sei plugin key <file>` makes a key, and `sei plugin pack <folder> --key <file>` signs with it. Your users then see that the next version is from you too. Keep the file: who has it can publish as you.

## Publish a new version

Raise the `version` of the package, with numbers and dots only, such as `1.10.0`. If your users trust your later versions, this one takes the place of the old one without a question, as long as it asks for nothing more.

Before that, Sei starts it once with a `call` for `sei.check`. Any answer in 10 seconds will do, also `failed`. `sei_plugin::serve` gives one.
