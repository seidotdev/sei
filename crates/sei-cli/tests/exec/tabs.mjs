// Two tabs of a real browser that use a Space at the same time, driven by WebDriver. Prints as JSON
// which device they were.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import http from "node:http";
import net from "node:net";
import path from "node:path";

const { driver, link, relay } = JSON.parse(process.argv[2]);
const app = import.meta.dirname;

// What each tab does, and tells in its title.
const page = `
if (location.hash === "#old") delete globalThis.SharedWorker;
const { SeiClient, pair } = await import("/node_modules/@sei_dev/sdk/index.js");
const tell = (what) => (document.title = JSON.stringify(what));
const ask = { threadId: "system:page", runId: "r", messages: [],
  forwardedProps: { sei: { version: "1.0", kind: "observe", operation: "feed.watch" } } };
try {
  const link = new URLSearchParams(location.search).get("link");
  if (link) localStorage.known = await pair(link, { label: "tabs" });
  const sei = new SeiClient(localStorage.known, { changed: (known) => (localStorage.known = known) });
  const feed = await sei.fetch("/ag-ui", { method: "POST", body: JSON.stringify(ask),
    headers: { "content-type": "application/json" } });
  let watching = true;
  feed.text().finally(() => (watching = false));
  for (let answers = 1; ; answers++) {
    const { devices } = await sei.call("device.list");
    const device = devices.find((device) => device.label === "tabs").endpoint_id;
    tell({ answers, watching, device });
    await new Promise((done) => setTimeout(done, 100));
  }
} catch (e) {
  tell({ failed: e.details?.reason ?? String(e.stack) });
}`;
const files = { "/": ["text/html", '<script type="module" src="/page.js"></script>'] };
files["/page.js"] = ["text/javascript", page];
const types = { ".js": "text/javascript", ".wasm": "application/wasm" };
// As strict as it can be.
const policy = [
  "default-src 'none'",
  "script-src 'self' 'wasm-unsafe-eval'",
  "worker-src 'self'",
  `connect-src 'self' ${relay} ${relay.replace("http", "ws")}`,
  "require-trusted-types-for 'script'",
].join("; ");
const site = http.createServer(async (request, answer) => {
  const { pathname } = new URL(request.url, "http://localhost");
  try {
    const type = types[path.extname(pathname)];
    const [kind, body] = files[pathname] ?? [type, await readFile(path.join(app, pathname))];
    answer.writeHead(200, { "content-type": kind, "content-security-policy": policy });
    answer.end(body);
  } catch {
    answer.writeHead(404).end();
  }
});
const listens = (server) => new Promise((done) => server.listen(0, "127.0.0.1", done));
await listens(site);
const home = `http://localhost:${site.address().port}/`;

const free = net.createServer();
await listens(free);
const { port } = free.address();
await new Promise((done) => free.close(done));
const driving = spawn(driver, [`--port=${port}`], { stdio: ["ignore", "ignore", "inherit"] });

async function drive(method, path, body) {
  const url = `http://127.0.0.1:${port}${path}`;
  const headers = { "content-type": "application/json" };
  const answer = await fetch(url, { method, headers, body: body && JSON.stringify(body) });
  const { value } = await answer.json();
  assert(answer.ok, `${method} ${path}: ${JSON.stringify(value)}`);
  return value;
}

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** What `call` gives once it is what is wanted. */
async function until(what, call) {
  let last;
  for (const end = Date.now() + 30_000; Date.now() < end; await sleep(100)) {
    try {
      if ((last = await call())) return last;
    } catch (e) {
      last = e;
    }
  }
  throw new Error(`${what}: ${last}`);
}

let session;
try {
  await until("the driver", () => drive("GET", "/status"));
  const alwaysMatch = {
    "goog:chromeOptions": { args: ["--headless=new", "--no-sandbox", "--disable-dev-shm-usage"] },
    "moz:firefoxOptions": { args: ["-headless"] },
  };
  delete alwaysMatch[driver.includes("gecko") ? "goog:chromeOptions" : "moz:firefoxOptions"];
  const begun = await drive("POST", "/session", { capabilities: { alwaysMatch } });
  session = `/session/${begun.sessionId}`;
  const { browserName, browserVersion } = begun.capabilities;
  console.error(browserName, browserVersion);

  const blank = await drive("GET", `${session}/window`);
  const tab = async (url) => {
    const { handle } = await drive("POST", `${session}/window/new`, { type: "tab" });
    await drive("POST", `${session}/window`, { handle });
    await drive("POST", `${session}/url`, { url: home + url });
    return handle;
  };
  /** What a tab tells, once it does what is wanted. */
  const told = async (handle, wanted) => {
    let now;
    const good = async () => {
      await drive("POST", `${session}/window`, { handle });
      now = JSON.parse((await drive("GET", `${session}/title`)) || "{}");
      return now.failed || wanted(now);
    };
    await until("a tab", good).catch((e) => assert.fail(`${e.message}: ${JSON.stringify(now)}`));
    return now;
  };
  /** It gets answers, and did not lose what it watches. */
  const goes = async (handle) => {
    const { answers } = await told(handle, (now) => now.answers);
    const now = await told(handle, (now) => now.answers > answers + 3);
    assert(now.watching, JSON.stringify(now));
    return now;
  };

  const old = await told(await tab(`?link=${encodeURIComponent(link)}#old`), () => false);
  assert.equal(old.failed, "browser", "it cannot share, so it uses nothing");
  const first = await tab(`?link=${encodeURIComponent(link)}`);
  const { device } = await goes(first);
  const second = await tab("");
  assert.equal((await goes(second)).device, device);
  await goes(first);
  await goes(second);
  const close = async (handle) => {
    await drive("POST", `${session}/window`, { handle });
    await drive("DELETE", `${session}/window`);
    await drive("POST", `${session}/window`, { handle: blank });
  };
  await close(first);
  await goes(second);
  // One that uses no Space keeps the worker there, which has to notice that nobody else does.
  await told(await tab("?link=nothing"), () => false);
  await close(second);
  await sleep(2000);
  await goes(await tab(""));
  console.log(JSON.stringify({ device }));
} finally {
  if (session) await drive("DELETE", session);
  driving.kill();
  site.close();
}
