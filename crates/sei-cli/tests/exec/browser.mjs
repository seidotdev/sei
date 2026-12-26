// A web site and a real browser, driven by WebDriver, for the scripts next to this one.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import http from "node:http";
import net from "node:net";
import path from "node:path";

const types = { ".js": "text/javascript", ".wasm": "application/wasm" };
const listens = (server) => new Promise((done) => server.listen(0, "127.0.0.1", done));

/** Serve `files`, and what is installed here, with this content security `policy`. */
export async function site(files, policy) {
  const server = http.createServer(async (request, answer) => {
    const { pathname } = new URL(request.url, "http://localhost");
    try {
      const type = types[path.extname(pathname)];
      const file = path.join(import.meta.dirname, pathname);
      const [kind, body] = files[pathname] ?? [type, await readFile(file)];
      answer.writeHead(200, { "content-type": kind, "content-security-policy": policy });
      answer.end(body);
    } catch {
      answer.writeHead(404).end();
    }
  });
  await listens(server);
  return { home: `http://localhost:${server.address().port}/`, close: () => server.close() };
}

export const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** Give `use` a browser: `tab` opens a page in it, `told` reads what a page tells in its title. */
export async function browse(driver, use) {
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
      await drive("POST", `${session}/url`, { url });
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
    const close = async (handle) => {
      await drive("POST", `${session}/window`, { handle });
      await drive("DELETE", `${session}/window`);
      await drive("POST", `${session}/window`, { handle: blank });
    };
    await use({ tab, told, close });
  } finally {
    if (session) await drive("DELETE", session);
    driving.kill();
  }
}
