// An example of a whole application for Sei: one person with two devices, `desk` and `phone`.
//
//   node main.mjs <file>
//
// <file> is JSON with `invitation`, a link from `sei device pair --allow all`, and `folder`, a Git project on
// the machine of the Space. The Space needs a coding CLI, and `agent/scout`, an agent that runs somewhere else.
// Both are test agents here: what they are asked to do, such as "fake:ask", are words that these two know.
//
// Each step shows one part of Sei and checks it. The last line is a report in JSON.
import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import { readFile } from "node:fs/promises";
import { crc32, deflateSync } from "node:zlib";
import { newKey } from "@sei_dev/sdk";
import { drawPanel, press, readPanel } from "./panel.mjs";
import { Device, a2ui, lostTurn, turn } from "./sei.mjs";

const { invitation, folder } = JSON.parse(await readFile(process.argv[2], "utf8"));

const report = {
  steps: {},
  authorizations: 0,
  daily: 0,
  sdk_calls: ["load", "pair", "newKey", "SeiClient", "SeiClient.fetch"],
  versions: {},
};

// ---- Helpers ----

const say = (text) => console.log(text);
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");

/** A person lets a device in. */
function grants(what) {
  report.authorizations += 1;
  say(`  (a person grants, ${report.authorizations}: ${what})`);
}

/** A person decides something in everyday use. */
function decides(what) {
  report.daily += 1;
  say(`  (a person acts, ${report.daily}: ${what})`);
}

/** Checks that the Space refuses this, with a code or an HTTP status. */
async function refused(promise, expected) {
  await assert.rejects(promise, (error) => {
    assert([error.code, error.status].includes(expected), `expected ${expected}, got ${error.code}: ${error.message}`);
    return true;
  });
}

/** Looks again and again until there is something. */
async function until(what, look, ms = 15000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    const found = await look();
    if (found) return found;
    await sleep(50);
  }
  throw new Error(`not within ${ms} ms: ${what}`);
}

async function step(name, work) {
  const tooLong = sleep(60000).then(() => {
    throw new Error("it took more than a minute");
  });
  try {
    const summary = await Promise.race([work(), tooLong]);
    report.steps[name] = true;
    say(`ok ${name}: ${summary}`);
  } catch (error) {
    report.steps[name] = String(error.message).slice(0, 400);
    say(`NOT OK ${name}: ${error.stack}`);
  }
}

/** A device as the Space lists it. */
async function listed(device) {
  const { devices } = await desk.query("device.list");
  return devices.find((entry) => entry.id === device.id);
}

const rightsOf = (entry) => entry.scopes_json.map((scope) => scope.permission).sort();

/** How often the user said this in a conversation. */
const timesAsked = (messages, content) => messages.filter((message) => message.role === "user" && message.content === content).length;

const PHONE_RIGHTS = ["gate.approve", "terminal.read", "terminal.write", "workspace.read", "workspace.write"];

let desk;
let phone;
let project_id;
let workspace_id;
let stored; // a file of a message, for `file.open`
const sentByPhone = []; // commands to send again after the phone was shut out

// ---- Let two devices in ----

await step("pair", async () => {
  desk = await Device.pair("desk", invitation);
  grants("the invitation for desk");
  const may = await desk.capabilities();
  for (const operation of ["device.pair_create", "project.register", "bot.create"]) {
    assert(may.command.includes(operation), operation);
  }

  const { link } = await desk.command("device.pair_create", { allow: PHONE_RIGHTS, label: "phone" });
  grants("the invitation for phone");
  phone = await Device.pair("phone", link);
  await assert.rejects(Device.pair("thief", link), "an invitation works once");

  assert.deepEqual(rightsOf(await listed(phone)), PHONE_RIGHTS);
  assert(!(await phone.capabilities()).command.includes("project.register"));
  await refused(phone.command("project.register", { path: folder }), "SCOPE_FORBIDDEN");
  const count = may.query.length + may.command.length + may.observe.length;
  return `desk may do ${count} operations; phone may not add a project`;
});

// ---- Reach the Space from anywhere ----

await step("relay", async () => {
  // An application leaves the way to the SDK. Only to test the relay, this blocks every other address.
  const { relay } = (await desk.query("space.address")).paths;
  const WebSocket = globalThis.WebSocket;
  globalThis.WebSocket = function (url) {
    if (!String(url).startsWith(relay.url)) throw new Error("blocked by this test");
    return new WebSocket(url);
  };
  for (const device of [desk, phone]) {
    device.connect();
    await device.capabilities();
    assert.equal((await listed(device)).last_transport, "e2ee_relay");
  }
  return "both found the Space again through the relay";
});

// ---- Agree on versions ----

await step("versions", async () => {
  const { versions, interactions } = await desk.capabilities();
  report.versions = {
    binding: versions,
    protocols: interactions.map((entry) => `${entry.protocol}@${entry.version}`),
    panels: interactions.flatMap((entry) => entry.panels),
  };

  const list = { kind: "query", operation: "project.list", arguments: {} };
  const [started] = await desk.all(list, { protocolVersion: "1.7" });
  assert.equal(started.protocolVersion, "1.0", "another version with the same first number");
  await refused(desk.all(list, { protocolVersion: "9.0" }), "INVALID_PARAMS");
  await refused(desk.all({ ...list, version: "9.0" }), "INVALID_PARAMS");
  await refused(desk.query("no.such.thing"), "INVALID_PARAMS");
  return JSON.stringify(report.versions);
});

// ---- Projects and Bots ----

await step("projects_and_bots", async () => {
  ({ project_id } = await desk.command("project.register", { path: folder }));
  const projects = await desk.query("project.list");
  assert(projects.some((project) => project.project_id === project_id && project.path === folder));

  await desk.command("bot.create", {
    slug: "coder",
    title: "Coder",
    specialty: "Works on the garden.",
    harness: "codex",
    projects: [project_id],
  });
  await desk.command("bot.create", {
    slug: "scout",
    title: "Scout",
    specialty: "Looks things up.",
    harness: "agent/scout",
  });

  const coder = async () => (await phone.query("bot.list", { bot: "@coder" }))[0];
  await desk.command("bot.change", { bot: "@coder", change: "pause" });
  assert((await coder()).paused_at, "phone sees that it is paused");
  await desk.command("bot.change", { bot: "@coder", change: "resume" });
  assert.equal((await coder()).paused_at, null);
  assert.deepEqual((await coder()).projects, [project_id]);
  return "garden added; @coder and @scout made; @coder paused and resumed";
});

// ---- Talk ----

await step("talk", async () => {
  const seen = phone.follow("@scout");
  const answer = await turn(desk.agent("@scout"), "please look it up");
  assert.equal(answer.outcome, "success");
  assert(answer.said.length);
  assert(
    answer.newMessages.some((message) => message.role === "tool"),
    "it used a tool of its own",
  );
  await until("phone sees the same answer", () =>
    answer.said.every((said) => seen.messages.some((message) => message.id === said.id && message.content === said.content)),
  );
  // What the user said has another ID there than the one that this client made up.
  const question = seen.messages.find((message) => message.id === answer.result.input);
  assert.equal(question.content, "please look it up");

  // The connection is lost before the end of an answer. The same message again gives all of it.
  const agent = desk.agent("@scout");
  agent.addMessage({ id: newKey(), role: "user", content: "take a while" });
  const lost = await lostTurn(agent);
  assert(lost.words && !lost.finished, "it was broken off before the end");
  const whole = await turn(agent);
  assert(whole.text.startsWith(lost.words), `${lost.words} / ${whole.text}`);
  assert.equal(timesAsked(seen.messages, "take a while"), 1);

  // An answer that begins well can still fail.
  let failure;
  try {
    await turn(desk.agent("@scout"), "fail late");
  } catch (error) {
    failure = error.message;
  }
  assert(failure, "a failure looked like a success");
  seen.abortRun();
  return `both read "${answer.text}"; "${lost.words}" was lost, then all of "${whole.text}" came; the late failure: ${failure}`;
});

await step("both_at_once", async () => {
  const questions = ["from desk\nplease look it up", "from phone\nplease look it up"];
  const answers = await Promise.all([
    turn(desk.agent("@scout"), questions[0]),
    turn(phone.agent("@scout"), questions[1]),
  ]);
  const seen = phone.follow("@scout");
  await until("the history", () => seen.messages.length);
  for (const [i, answer] of answers.entries()) {
    assert(answer.text);
    assert.equal(timesAsked(seen.messages, questions[i]), 1);
    assert.equal(seen.messages.find((message) => message.id === answer.result.input).content, questions[i]);
    for (const said of answer.said) {
      assert.equal(seen.messages.filter((message) => message.id === said.id).length, 1);
    }
  }
  assert.notEqual(answers[0].result.input, answers[1].result.input);
  seen.abortRun();
  return "two messages, two answers, each once";
});

// ---- Approve what an agent asks for ----

await step("approval", async () => {
  const feed = phone.observe("feed.watch", { cards: true });
  const { work_item_id } = await desk.command("work_item.create", { project_id, title: "fake:ask" });
  await desk.command("work_item.run_again", { work_item_id });
  // The phone watched all the time, so it heard of it by itself.
  const cards = () => feed.seen.filter((event) => event.name === "dev.sei.feed.cards").at(-1)?.value.data.cards ?? [];
  await until("a card", () => cards().some((card) => card.work_item_id === work_item_id && card.needs_you));
  feed.stop();
  const waiting = await phone.query("gate.list", { pending: true });
  const { gate_id, requests } = waiting.find((gate) => gate.work_item_id === work_item_id);
  say(drawPanel(readPanel(await phone.openPanel({ gate_id }))));
  say(`  as data: ${JSON.stringify(requests)}`);
  assert.equal(requests[0].params.command, "touch ran.txt");

  decides("approves on the phone");
  const approve = ["gate.resolve", { gate_id, answer: "approve" }, newKey()];
  sentByPhone.push(approve);
  const first = await phone.command(...approve);
  assert.equal(first.status, "approved");
  assert.deepEqual(await phone.command(...approve), first, "the same command again gives the same answer");
  await refused(desk.command("gate.resolve", { gate_id, answer: "deny" }), "CARD_CLOSED");

  const task = await until("the Task is done", async () => {
    const [found] = await desk.query("work_item.board", { work_item_id });
    return found.runs[0].outcome && found;
  });
  assert.equal(task.runs.length, 1);
  assert.equal(task.runs[0].outcome, "completed");
  return "approved on phone, done once; desk was too late to deny";
});

// ---- Fill in a panel on two devices ----

const openPanel = async (device, panel_id) => readPanel(await device.openPanel({ panel_id }));

/** Presses the button of a panel, as a turn of the conversation that the panel is from. */
function pressButton(device, panel) {
  const sei = { version: "1.0", a2ui: { ...a2ui, ...press(panel) } };
  return turn(device.agent("@scout"), undefined, { forwardedProps: { sei } });
}

await step("panel", async () => {
  const form = readPanel((await turn(desk.agent("@scout"), "make a form")).panels[0]);
  say(drawPanel(form));
  const panel_id = form.instanceId;
  const was = form.model.branch;

  // Desk types. Phone watches the panel, and sees it.
  const live = phone.observe("watch", { resources: [{ operation: "panel.open", arguments: { panel_id } }] });
  const { draft_id } = await desk.command("panel.edit", {
    panel_id,
    revision: form.revision,
    changes: [{ path: "/branch", was, value: "dev" }],
  });
  await until("phone sees what desk typed", () =>
    live.seen.some((event) => event.type === "ACTIVITY_SNAPSHOT" && readPanel(event).model.branch === "dev"),
  );
  live.stop();

  // Phone had typed something else meanwhile. Nothing can be sent until the user has settled that.
  const edit = ["panel.edit", { panel_id, draft_id, changes: [{ path: "/branch", was, value: "main" }] }, newKey()];
  sentByPhone.push(edit);
  await phone.command(...edit);
  const both = await openPanel(desk, panel_id);
  const [conflict] = both.draft.conflicts;
  say(`${drawPanel(both)}\n    ! phone wrote "${conflict.other}" there`);
  assert.equal(both.model.branch, "dev");
  assert.equal(conflict.path, "/branch");
  assert.equal(conflict.other, "main");
  await refused(pressButton(desk, both), 409);

  decides('settles the conflict: "main" counts');
  await desk.command("panel.edit", {
    panel_id,
    draft_id,
    settles: [conflict.id],
    changes: [{ path: "/branch", was: "dev", value: "main" }],
  });
  const settled = await openPanel(desk, panel_id);
  assert.equal(settled.model.branch, "main");
  assert.equal((settled.draft.conflicts ?? []).length, 0);
  await refused(pressButton(phone, both), 409); // phone still shows the panel as it was

  const next = readPanel((await pressButton(desk, settled)).panels.at(-1));
  say(drawPanel(next));
  assert.match(next.summary, /Which branch now\?/);
  await refused(pressButton(desk, settled), 409);
  const late = [{ path: "/branch", was: "main", value: "late" }];
  await assert.rejects(desk.command("panel.edit", { panel_id, draft_id, changes: late }));
  return `"main" was sent once; the old button and the old draft are over`;
});

// ---- Give an agent tools of this application ----

const lamp = { on: false, writes: 0 };
const carriedOut = new Set(); // an application writes this down, to know it after a crash

const tools = [
  {
    name: "lamp",
    description: "Turns the lamp of the desk on or off",
    parameters: { type: "object", properties: { on: { type: "boolean" } } },
    metadata: { sei: { effect: "write", version: "1", target: "Desk" } },
  },
  {
    name: "look",
    description: "Says whether the lamp of the desk is on",
    parameters: { type: "object" },
    metadata: { sei: { effect: "read", version: "1" } },
  },
];

/** Carries out the calls with these IDs, each one once, and adds what they gave for the next run. */
function carryOut(agent, ids) {
  const calls = agent.messages.flatMap((message) => message.toolCalls ?? []);
  for (const call of calls) {
    if (!ids.includes(call.id) || carriedOut.has(call.id)) continue;
    carriedOut.add(call.id);
    if (call.function.name === "lamp") {
      lamp.on = JSON.parse(call.function.arguments).on;
      lamp.writes += 1;
    }
    const content = `the lamp is ${lamp.on ? "on" : "off"}`;
    agent.addMessage({ id: newKey(), role: "tool", toolCallId: call.id, content });
  }
}

await step("tools", async () => {
  const agent = desk.agent("@scout");
  const readOnly = { sei: { version: "1.0", tools: { readOnly: true } } };
  const reading = await turn(agent, '{"calls":[["look",{}]]}', { tools, forwardedProps: readOnly });
  assert.equal(reading.calls.length, 1);
  carryOut(agent, reading.calls);

  // The reply to the result is lost. The same result again gives what the agent said to it.
  await lostTurn(agent, { tools });
  assert((await turn(agent, undefined, { tools })).text, "it goes on with the result");

  // One call for this application and one question for the user, at the same time.
  const both = '{"calls":[["lamp",{"on":true}]],"asks":[{"id":"q1","reason":"confirm","message":"Sure?"}]}';
  const asked = await turn(agent, both, { tools });
  assert.equal(asked.outcome, "interrupt");
  const [question] = asked.interrupts;

  // After a crash, this is how an application finds the calls that it was given.
  const { calls } = await desk.query("tool.list", { target: "@scout" });
  const mine = calls.filter((call) => call.state === "sending" && call.by === desk.id);
  assert.deepEqual(mine.map((call) => call.id), asked.calls);
  carryOut(agent, asked.calls);
  assert.deepEqual(lamp, { on: true, writes: 1 });

  decides(`answers "${question.message}" on the phone`);
  const resume = [{ interruptId: question.id, status: "resolved", payload: true }];
  const early = await turn(phone.agent("@scout"), undefined, { resume });
  assert.equal(early.result.waiting[0].name, "lamp", "it still waits for desk");

  // The official client goes on only without open questions, and does not know that phone answered this one.
  agent.pendingInterrupts = [];
  assert((await turn(agent, undefined, { tools })).text, "it goes on with all answers");
  assert.deepEqual((await desk.query("tool.list", { target: "@scout" })).calls, []);
  assert.equal(lamp.writes, 1);
  return "look and lamp carried out once each on desk, the question answered on phone";
});

// ---- Use a terminal ----

/** A terminal that a device follows. */
function followTerminal(device, surface_id) {
  const view = device.observe("surface.follow", { surface_id });
  const valuesOf = (name) => view.seen.filter((event) => event.name === name).map((event) => event.value.data);
  return {
    stop: view.stop,
    over: view.over,
    /** What this view types with. */
    input: async () => {
      const attached = await until("the terminal", () => valuesOf("dev.sei.surface.attached")[0]);
      return attached.input;
    },
    /** All output so far, without the codes for colours and the cursor. */
    text: () => {
      const pieces = valuesOf("dev.sei.surface.output").map((output) => Buffer.from(output.data ?? "", "base64"));
      return Buffer.concat(pieces)
        .toString()
        .replace(/\x1b(\[[0-?]*[ -/]*[@-~]|[>=])/g, "");
    },
    type: (generation, seq, text) =>
      device.command("surface.input", {
        surface_id,
        generation,
        seq,
        data: Buffer.from(text).toString("base64"),
      }),
  };
}

await step("terminal", async () => {
  ({ workspace_id } = (await desk.command("workspace.create", { project_id })).workspace);
  const { surface } = await desk.command("surface.open", { workspace_id });
  assert((await phone.query("surface.list")).surfaces.some((open) => open.id === surface.id));
  const atDesk = followTerminal(desk, surface.id);
  const atPhone = followTerminal(phone, surface.id);
  const deskInput = await atDesk.input();
  const phoneInput = await atPhone.input();

  // The second input arrives first, and the first one twice. Each one is typed once, in order.
  const second = atDesk.type(deskInput, 2, "123 > ty");
  await sleep(200);
  await atDesk.type(deskInput, 1, "printf ");
  await atDesk.type(deskInput, 1, "printf ");
  await atDesk.type(deskInput, 3, "ped.txt\n");
  await second;
  await refused(atDesk.type(deskInput, 1, "other"), "CONFLICT");

  const show = 'echo "typed=$(cat typed.txt) size=$(wc -c < typed.txt) ran=$(wc -l < ran.txt)"\n';
  await atPhone.type(phoneInput, 1, show);
  for (const view of [atDesk, atPhone]) {
    await until("the output", () => /typed=123 size= *3 ran= *1/.test(view.text()));
  }

  // What desk types belongs to the view that it closes.
  atDesk.stop();
  await atDesk.over;
  await sleep(500);
  await refused(atDesk.type(deskInput, 4, "echo late\n"), "CONFLICT");
  await sleep(300);
  assert(!atPhone.text().includes("late"));
  atPhone.stop();
  await desk.command("surface.close", { surface_id: surface.id });
  return "typed.txt holds 123, both devices saw it, and the late input was refused";
});

// ---- Send and read files ----

/** A picture as PNG, not compressed and with some noise, so that it is big. */
function makePicture(width, height) {
  const chunk = (type, data) => {
    const named = Buffer.concat([Buffer.from(type), data]);
    const length = Buffer.alloc(4);
    const check = Buffer.alloc(4);
    length.writeUInt32BE(data.length);
    check.writeUInt32BE(crc32(named));
    return Buffer.concat([length, named, check]);
  };
  const row = 1 + 3 * width;
  const pixels = randomBytes(height * row).map((byte) => 96 + (byte & 63));
  for (let y = 0; y < height; y++) pixels[y * row] = 0;
  const header = Buffer.alloc(13);
  header.writeUInt32BE(width, 0);
  header.writeUInt32BE(height, 4);
  header[8] = 8; // bits for each colour
  header[9] = 2; // red, green and blue
  return Buffer.concat([
    Buffer.from("\x89PNG\r\n\x1a\n", "latin1"),
    chunk("IHDR", header),
    chunk("IDAT", deflateSync(pixels, { level: 0 })),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

/** Sends a file in pieces. With `loseSecond`, the second piece loses its connection on the way. */
async function upload(device, name, bytes, { loseSecond = false } = {}) {
  const { resource_id, piece } = await device.command("file.start", {
    name,
    byte_length: bytes.length,
    sha256: sha256(bytes),
  });
  const put = (from, signal) => {
    const body = bytes.subarray(from, from + piece);
    const range = `bytes ${from}-${from + body.length - 1}/${bytes.length}`;
    return device.http(`/resources/${resource_id}`, {
      method: "PUT",
      headers: { "content-range": range },
      body,
      signal,
    });
  };
  const received = async () => (await device.query("file.status", { resource_id })).received;

  if (loseSecond) {
    await put(0);
    await assert.rejects(put(piece, AbortSignal.timeout(5)));
    say(`  the connection broke; ${await received()} of ${bytes.length} bytes are there`);
  }
  let from = await received();
  while (from < bytes.length) {
    await put(from);
    from = await received();
  }
  return device.command("file.commit", { resource_id });
}

/** Reads a file of a message in parts. */
async function download(device, which, partSize = 256 * 1024) {
  const file = await device.query("file.open", which);
  const parts = [];
  for (let from = 0; from < file.byte_length; from += partSize) {
    const headers = { range: `bytes=${from}-${from + partSize - 1}` };
    const answer = await device.http(`/resources/${file.resource_id}`, { headers });
    assert.equal(answer.status, 206);
    parts.push(Buffer.from(await answer.arrayBuffer()));
  }
  const bytes = Buffer.concat(parts);
  assert.equal(sha256(bytes), file.sha256);
  return bytes;
}

await step("files", async () => {
  const picture = makePicture(1500, 1400);
  const notes = Buffer.alloc(256 * 1024, "one line of notes\n");
  const sentPicture = await upload(desk, "garden.png", picture, { loseSecond: true });
  const sentNotes = await upload(desk, "notes.txt", notes);
  const content = "see the picture\nplease look it up";
  const { session_id, queue_item_id } = await desk.command("agent.send", {
    target: "@scout",
    content,
    attach: [{ upload: sentPicture.upload }, { upload: sentNotes.upload }],
  });

  // The ID of the message is that of the event with its files.
  const seen = phone.follow("@scout");
  const message = await until("the message", () => seen.messages.find((entry) => entry.content === content));
  seen.abortRun();
  stored = { agent_id: session_id, event_id: message.id, attachment: 0 };
  const gotPicture = await download(phone, stored);
  const gotNotes = await download(phone, { ...stored, attachment: 1 });
  assert.equal(gotPicture.length, sentPicture.bytes);
  assert(gotNotes.equals(notes), "a text comes back as it was");

  // `agent.send` does not wait for the answer. This does.
  const over = await desk.query("agent.queue_list", { target: "@scout", queue_item_id, wait: true });
  assert.equal(over.outcome, "succeeded");
  return `${picture.length} bytes of PNG became ${gotPicture.length} of ${sentPicture.media_type}; every sha256 fits`;
});

// ---- Stop everything, and go on ----

await step("stop", async () => {
  // A lot goes on: five things are watched, and a file is read over and over.
  const atScout = { target: "@scout" };
  const resources = [
    { operation: "feed.watch" },
    { operation: "session.attach", arguments: atScout },
    { operation: "session.attach", arguments: { target: "@coder" } },
  ];
  const watches = [
    desk.observe("watch", { resources }),
    desk.observe("feed.watch"),
    desk.observe("session.follow", atScout),
    phone.observe("feed.watch"),
    phone.observe("session.follow", atScout),
  ];
  let reading = true;
  let bytesRead = 0;
  const readAllTheTime = async () => {
    while (reading) bytesRead += (await download(desk, stored, 64 * 1024)).length;
  };
  const reader = readAllTheTime();
  let ended;
  const endless = turn(desk.agent("@scout"), "for ever").then(
    ({ outcome }) => {
      ended = `outcome ${outcome}`;
    },
    (error) => {
      ended = error.message;
    },
  );
  await until("@scout is at work", async () => (await desk.query("agent.get", atScout)).turn);
  await sleep(500);
  assert(!ended && bytesRead > 0, "there is load");

  // The answer comes as soon as the stop is in force. The state of each turn follows.
  const began = performance.now();
  const { stop } = await desk.command("estop.trigger", { wait: false });
  report.stop_ms = Math.round(performance.now() - began);
  const { turns } = await until("all is still", async () => {
    const { stops } = await desk.query("estop.status");
    const found = stops.find((entry) => entry.at === stop.at);
    const still = found.turns.every((entry) => entry.state !== "unconfirmed");
    return ended && still && found;
  });
  report.still_ms = Math.round(performance.now() - began);
  await endless;
  assert.notEqual(ended, "outcome success");
  assert(
    watches.every((watch) => !watch.ended),
    "watching goes on during a stop",
  );
  for (const watch of watches) watch.stop();
  reading = false;
  await reader;

  // Until the stop is released, a message is kept, but it waits.
  const agent = desk.agent("@scout");
  const question = "are you there?\nplease look it up";
  await refused(turn(agent, question), "QUEUE_PAUSED");
  await desk.command("estop.release", { at: stop.at });
  assert.deepEqual((await desk.query("estop.status")).stops, []);

  // Nothing starts again by itself: the user first looks at the message that was cut off.
  const { items } = await desk.query("agent.queue_list", atScout);
  const cut = items.find((item) => item.needs_review);
  say(`  (a person looks at the message that was cut off: ${cut.reason})`);
  await desk.command("agent.queue_resume", { target: "@scout", reviewed: cut.queue_item_id });

  // The same message again gives its answer.
  const answer = await turn(agent);
  assert(answer.text, "@scout answers again");
  const seen = desk.follow("@scout");
  await until("the history", () => seen.messages.length);
  assert.equal(timesAsked(seen.messages, question), 1);
  seen.abortRun();

  const states = turns.map((entry) => entry.state).join(", ");
  return (
    `accepted after ${report.stop_ms} ms, still after ${report.still_ms} ms (${states}; "${ended}"), ` +
    `${bytesRead} bytes read meanwhile; then @scout answered again: "${answer.text}"`
  );
});

// ---- Take rights away, and shut a device out ----

await step("devices", async () => {
  const live = phone.observe("feed.watch");
  await until("phone watches", () => live.seen.length);
  const left = PHONE_RIGHTS.filter((right) => !right.startsWith("terminal"));
  await desk.command("device.set_access", { device_id: phone.id, allow: left });
  await until("its open answer ends", () => live.ended, 3000);
  assert.deepEqual(rightsOf(await listed(phone)), left);
  assert(!(await phone.capabilities()).observe.includes("surface.follow"));
  await refused(phone.command("surface.open", { workspace_id }), "SCOPE_FORBIDDEN");

  await desk.command("device.revoke", { device_id: phone.id });
  await refused(phone.query("project.list"), "DEVICE_REVOKED");
  for (const command of sentByPhone) await refused(phone.command(...command), "DEVICE_REVOKED");
  assert((await listed(phone)).revoked_at);
  assert.equal((await listed(desk)).revoked_at, null);
  assert((await desk.query("project.list")).length > 0);
  say(`  desk came over ${(await listed(desk)).last_transport}`);
  return `phone lost its terminals (its watching ended: ${live.ended}), then everything; desk goes on`;
});

say(JSON.stringify(report));
process.exit(0);
