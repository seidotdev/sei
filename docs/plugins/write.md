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
| `requires` | Members of this file without which it must not run. A Sei that does not know one refuses the plugin |

Raise the `version` of a capability when a question or an answer that was right before no longer is.

## What the program and Sei say

One JSON object in each line, on standard input and output. Standard error is for you.

| Sei says | The program says |
|---|---|
| `{"call": {"capability", "version", "input", "plugin", "project"}}` | `{"done": {"output": …}}` or `{"failed": {"why": "…"}}`, and then it ends |
| `{"answer": {"id", "output"}}` or `{"refused": {"id", "why"}}` | `{"ask": {"id", "capability", "version", "input"}}`, with a new `id` each time |

- `plugin` is the folder with your files, and `project` the one with the files of the project, if you may read it. Both are read-only. `/tmp` is yours for this one call.
- There is no network and no other program to start. The user chooses who answers what you `ask`.
- Keep nothing between two calls. A call can end at any time, and it is never made twice.
- A line has at most 4 MB. Members that you do not know can be added, so pass over them.

In Rust, `sei_plugin::serve` does all of this.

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
  - `{"refused": "…"}`, when Sei did not do what the last step said. The state is the one from before that step

Its `output` has the new `state`, at most 64 KB, and exactly one of these:

| Step | What Sei does |
|---|---|
| `"wait": {"on": ["check_run.completed"], "match": {"check_run.head_sha": "…"}, "hours": 24}` | Wait for such an event from the same channel, at most 90 days |
| `"task": {"title", "objective", "done_when", "harness"}` | Have an agent do this. There is one Task for each piece of work |
| `"again": {"say", "harness"}` | Have the same Task go on, with this added |
| `"done": "…"` | End it, with a last word for the user |

A step can be asked for twice, and only one answer counts. So only decide in it, and do nothing.

## Sign it

`sei plugin key <file>` makes a key, and `sei plugin pack <folder> --key <file>` signs with it. Your users then see that the next version is from you too. Keep the file: who has it can publish as you.
