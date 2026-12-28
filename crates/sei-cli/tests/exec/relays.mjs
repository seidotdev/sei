// The web package while one of the two relays of a Space falls silent, or blocks this device. Prints
// what it saw as JSON.
import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { SeiClient, load, newKey, pair } from "@sei_dev/sdk";

const { session, link, other, blocks, silence } = JSON.parse(process.argv[2]);
await load(await readFile(fileURLToPath(import.meta.resolve("@sei_dev/sdk/core.wasm"))));

const opened = [];
globalThis.WebSocket = class extends WebSocket {
  constructor(...args) {
    super(...args);
    opened.push(String(args[0]).replace("ws", "http").startsWith(other) ? "other" : "first");
  }
};
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

const kept = await pair(link, { label: "page" });
const client = new SeiClient(kept);
await client.call("agent.queue_list", { target: session });
const events = [];
const watcher = new SeiClient(kept);
const followed = (async () => {
  for await (const seen of watcher.follow(session)) {
    if (seen.type === "event") events.push(seen.event.id);
  }
})();
// Longer than it takes to look elsewhere.
await sleep(9000);
assert(!opened.includes("other"), "it left a relay that works");

const had = opened.length;
await writeFile(silence, "");
if (blocks) {
  const start = performance.now();
  const heard = [await followed.catch((why) => why)];
  const took = performance.now() - start;
  heard.push(await client.call("agent.queue_list", { target: session }).catch((why) => why));
  for (const why of heard) {
    assert.equal(why?.details?.reason, "relay_refused", String(why));
    assert(!why.passes && why.message.includes("blocked"), why.message);
  }
  assert(took < 5000, `${took} ms`);
  await sleep(9000);
  assert(opened.length > had && !opened.includes("other"), `it got around that: ${opened}`);
  console.log("{}");
  process.exit();
}
// The Space takes the message, and its answer never comes.
await sleep(500);
const start = performance.now();
await client.call("agent.send", { target: session, content: "then test it" }, { key: newKey() });
const took = performance.now() - start;
await client.call("session.stop", { session_id: session });
await followed;
assert.equal(opened.at(-1), "other");

// Whoever comes next goes there first.
await client.close();
await watcher.close();
// The connection goes a moment after its last use.
await sleep(500);
const before = opened.length;
const again = new SeiClient(kept);
await again.call("agent.queue_list", { target: session });
await again.close();
assert.deepEqual(opened.slice(before), ["other"]);

console.log(JSON.stringify({ events, took }));
