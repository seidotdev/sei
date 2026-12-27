// What a page uses. The protocol is in `core.js`, and the connections of all tabs are in `hub.js`.
import init, { Follower, Link, backoff, learned, moved as found, pair as enrol } from "./core.js";
import { open, place } from "./hub.js";

/** How long a Space may take to greet, with the time to find it. */
const GREETING = 15000;
/** How often a request with a key is asked again after its connection was lost. */
const TRIES = 5;
/** What a stream is for. The first goes first when not everything fits. */
const CONTROL = 0;
const TERMINAL = 1;
const BULK = 2;

/** What a request is for. What ends at once goes before what is only watched. */
function kindOf(path, body) {
  if (path !== "/ag-ui") return BULK;
  let sei;
  try {
    sei = JSON.parse(new TextDecoder().decode(body))?.forwardedProps?.sei;
  } catch {
    // The Space says what is wrong with it.
  }
  if (["command", "query"].includes(sei?.kind)) return CONTROL;
  return sei?.operation === "surface.follow" ? TERMINAL : BULK;
}

let loading;
let core;

/** Load the core. Only needed where it does not lie next to this file, and before anything else. */
export function load(source) {
  return (loading ??= (async () => {
    // As the worker can get it too.
    if (typeof source === "string" || source instanceof URL) {
      source = new URL(source, globalThis.location?.href).href;
    } else if (source instanceof Response) source = await source.arrayBuffer();
    core = source;
    await init(source && { module_or_path: source });
  })());
}

export class SeiError extends Error {
  constructor({ code, message, details, passes }) {
    super(message);
    this.name = "SeiError";
    this.code = code;
    this.details = details ?? undefined;
    /** Whether trying again can help without anybody doing something first. */
    this.passes = passes;
  }
}

const gone = (message) => new SeiError({ code: "HOST_UNREACHABLE", message, passes: true });

/** What the core throws is JSON. */
function rethrown(e) {
  throw typeof e === "string" ? new SeiError(JSON.parse(e)) : e;
}

function made(call) {
  try {
    return call();
  } catch (e) {
    rethrown(e);
  }
}

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** A key for one change. The same change asked for again with it is made once. */
export const newKey = () => crypto.randomUUID();

let shared;

/** Has a stream opened by the one who holds the connections, which is no part of this tab. */
function hub() {
  if (shared) return shared;
  // A program has no tabs.
  if (!globalThis.SharedWorker && globalThis.process?.versions?.node) return (shared = open);
  if (!globalThis.SharedWorker || !globalThis.navigator?.locks) {
    throw new SeiError({
      code: "HOST_UNREACHABLE",
      message:
        "this browser cannot share one connection between its tabs. Use a newer one, such as " +
        "Chrome 148 on Android, and open the page with https:// or on localhost",
      details: { reason: "browser" },
      passes: false,
    });
  }
  let worker;
  try {
    // Bundlers look for exactly this.
    worker = new SharedWorker(new URL("./hub.js", import.meta.url), { type: "module", name: "sei" });
  } catch (e) {
    if (!(e instanceof TypeError && globalThis.trustedTypes)) throw e;
    const policy = trustedTypes.createPolicy("sei", { createScriptURL: (url) => url });
    const url = policy.createScriptURL(new URL("./hub.js", import.meta.url).href);
    worker = new SharedWorker(url, { type: "module", name: "sei" });
  }
  // Its file is not there, or the page does not allow it.
  worker.onerror = () => {
    shared = undefined;
    const message = "the worker of @sei_dev/sdk, hub.js, could not be started";
    const why = { code: "INTERNAL", message, passes: false };
    for (const broken of wires) broken(new SeiError(why));
  };
  worker.port.postMessage({ core });
  // Held for as long as this tab is there.
  const lock = crypto.randomUUID();
  navigator.locks.request(lock, () => {
    worker.port.postMessage({ lock });
    return new Promise(() => {});
  });
  return (shared = (stream) => worker.port.postMessage(stream, [stream.port]));
}

/** What to tell each open stream when the worker is gone. */
const wires = new Set();

/**
 * Open a stream to the Space. `heard` gets the bytes that arrive, and `lost` why nothing more comes,
 * unless this side closed it. `anew` is for a place that was just learned.
 */
function wire({ known, anew, kind }, heard, lost) {
  const { port1: port, port2 } = new MessageChannel();
  const close = () => {
    if (wires.delete(broken)) port.postMessage(null);
  };
  const broken = (why) => {
    if (!wires.has(broken)) return;
    close();
    lost(why);
  };
  port.onmessage = ({ data }) => {
    if (typeof data === "string") broken(new SeiError(JSON.parse(data)));
    else if (wires.has(broken)) heard(data);
  };
  hub()({ known, anew, kind, port: port2 });
  wires.add(broken);
  return { send: (bytes) => bytes.length && port.postMessage(bytes), close };
}

/**
 * Greet the Space with `machine` over a stream. Resolves once it is open. `heard` gets everything
 * after that, and `lost` why it ended, unless this side closed it.
 */
function greet(to, machine, heard, lost) {
  return new Promise((opened, failed) => {
    let greeting = true;
    const flush = () => over.send(machine.outgoing());
    const late = setTimeout(() => end(gone("the Space did not answer in time")), GREETING);
    const end = (why) => {
      clearTimeout(late);
      over.close();
      if (greeting) failed(why);
      else lost(why);
    };
    const over = wire(
      to,
      (bytes) => {
        machine.hear(bytes);
        try {
          for (let told; (told = made(() => machine.happened())); ) {
            told = JSON.parse(told);
            if (greeting && told.is === "stop") throw new SeiError(told.error);
            if (greeting && told.is === "again") throw gone("the Space did not let this in");
            if (greeting) {
              greeting = false;
              clearTimeout(late);
              flush();
              opened([told.ready, { flush, close: over.close }]);
            } else heard(told);
          }
        } catch (e) {
          end(e);
        }
      },
      end,
    );
    flush();
  });
}

/**
 * Answer an invitation. Gives the text to keep for {@link SeiClient}: it holds a private key, so
 * keep it where only this page can read it.
 */
export async function pair(invitation, { label = "Browser" } = {}) {
  await load();
  // Not for a browser that could not use it afterwards.
  hub();
  return enrol(invitation, label).catch(rethrown);
}

/**
 * The text to keep instead of `space`, when the Space uses another relay now or moved while this page
 * was away. `link` is what `sei space link` prints, and is good for five minutes. This is no pairing:
 * the device stays the same.
 */
export async function moved(space, link) {
  await load();
  return made(() => found(space, link));
}

/** An HTTP/1.1 answer, read from the bytes that `more` gives. */
class Said {
  #held = new Uint8Array();
  #more;

  constructor(more) {
    this.#more = more;
  }

  async #line() {
    for (let from = 0; ; ) {
      const end = this.#held.indexOf(10, from);
      if (end >= 0) {
        const line = new TextDecoder().decode(this.#held.subarray(0, end));
        this.#held = this.#held.subarray(end + 1);
        return line.replace(/\r$/, "");
      }
      from = this.#held.length;
      const more = await this.#more();
      const held = new Uint8Array(from + more.length);
      held.set(this.#held);
      held.set(more, from);
      this.#held = held;
    }
  }

  /** At most `most` bytes. */
  async #some(most) {
    if (!this.#held.length) this.#held = await this.#more();
    const some = this.#held.slice(0, most);
    this.#held = this.#held.subarray(some.length);
    return some;
  }

  async *#body(length) {
    const chunked = length === undefined;
    do {
      let left = length ?? parseInt(await this.#line(), 16);
      if (!(left >= 0)) throw gone("the answer makes no sense");
      if (chunked && left === 0) {
        // What may follow is of no use, but it has an end.
        while (await this.#line());
        return;
      }
      while (left > 0) {
        const some = await this.#some(left);
        left -= some.length;
        yield some;
      }
      if (chunked) await this.#line();
    } while (chunked);
  }

  /** `close` is called when no more of the answer is wanted. */
  async answer(close) {
    const status = Number((await this.#line()).split(" ")[1]);
    const headers = new Headers();
    for (let line; (line = await this.#line()); ) {
      const colon = line.indexOf(":");
      headers.append(line.slice(0, colon), line.slice(colon + 1).trim());
    }
    const chunked = headers.get("transfer-encoding") === "chunked";
    const pieces = this.#body(chunked ? undefined : Number(headers.get("content-length") ?? 0));
    const body = new ReadableStream({
      pull: async (to) => {
        try {
          const { done, value } = await pieces.next();
          if (!done) return to.enqueue(value);
          to.close();
        } catch (e) {
          to.error(e);
        }
        close();
      },
      cancel: close,
    });
    const empty = status === 204 || status === 304;
    if (empty) close();
    return new Response(empty ? null : body, { status, headers });
  }
}

/** A Space this browser is paired with. */
export class SeiClient {
  #known;
  #changed;
  #link;
  #waiting = new Map();

  /** `changed` gets the text to keep from then on, when the Space can be found elsewhere. */
  constructor(known, { changed = () => {} } = {}) {
    this.#known = known;
    this.#changed = changed;
  }

  async #connect(kind, machine, heard, lost) {
    await load();
    // More moves than that were not made while this page was away.
    for (let i = 0; i < 8; i++) {
      const known = this.#known;
      const [ready, over] = await greet({ known, kind, anew: i > 0 }, machine(), heard, lost);
      const now = made(() => learned(known, JSON.stringify(ready), this.#known));
      if (now !== this.#known) this.#changed((this.#known = now));
      if (place(now) === place(known)) return over;
      // It is somewhere else now, or gave this device something else to show its relay.
      over.close();
    }
    throw gone("the Space moves around");
  }

  /** The one stream for requests, which nothing that lasts can hold up. */
  #open() {
    return (this.#link ??= (async () => {
      let link;
      const over = await this.#connect(
        CONTROL,
        () => (link = made(() => new Link())),
        ({ is, id, result, error }) => {
          const waiting = this.#waiting.get(id);
          this.#waiting.delete(id);
          if (is === "done") waiting?.done(result);
          else waiting?.failed(new SeiError(error));
        },
        (why) => this.#lost(why),
      );
      return { link, over };
    })().catch((e) => {
      this.#link = undefined;
      throw Object.assign(e, { unasked: true });
    }));
  }

  /** Whether what still waits was carried out is not known. */
  #lost(why) {
    this.#link = undefined;
    const waiting = [...this.#waiting.values()];
    this.#waiting.clear();
    for (const { failed } of waiting) failed(Object.assign(why, { unanswered: true }));
  }

  /**
   * Ask for something, as in the protocol. Give a change a `key`: only then is it safe to ask
   * again when the connection is lost, which this does.
   */
  async call(method, params = {}, { key } = {}) {
    for (let lost = 0; ; lost++) {
      try {
        const { link, over } = await this.#open();
        return await new Promise((done, failed) => {
          const id = made(() => link.ask(method, JSON.stringify(params), key));
          this.#waiting.set(id, { done, failed });
          over.flush();
        });
      } catch (e) {
        const again = e.code === "DAEMON_SHUTTING_DOWN" || (key && (e.unanswered || e.unasked));
        if (!again || !e.passes || lost === TRIES) throw e;
      }
      await sleep(backoff(lost));
    }
  }

  /**
   * The `fetch` to give to an AG-UI client: it sends one request, such as `POST /ag-ui`, to this
   * Space over a verified connection, whatever host the address names. It never sends a request
   * twice. Requests made at the same time never wait for each other.
   */
  fetch = async (input, init = {}) => {
    if (input instanceof Request) {
      const { method, headers, signal } = input;
      init = { method, headers, signal, body: await input.arrayBuffer(), ...init };
      input = input.url;
    }
    const { pathname, search } = new URL(input, "http://sei.invalid");
    const { signal } = init;
    signal?.throwIfAborted();
    const sent = new Response(init.body ?? null);
    const headers = new Headers(init.headers);
    const type = sent.headers.get("content-type");
    if (type && !headers.has("content-type")) headers.set("content-type", type);
    const body = new Uint8Array(await sent.arrayBuffer());
    headers.set("host", "sei");
    headers.set("content-length", String(body.length));
    const method = (init.method ?? "GET").toUpperCase();
    if (!/^[A-Z]+$/.test(method)) throw new TypeError("this is no HTTP method");
    const lines = [...headers].map(([name, value]) => `${name}: ${value}\r\n`).join("");
    const head = `${method} ${pathname}${search} HTTP/1.1\r\n${lines}\r\n`;

    // This also learns where the Space is from now on.
    await this.#open();
    signal?.throwIfAborted();
    const pieces = [];
    let wake = () => {};
    let why;
    const over = wire(
      { known: this.#known, kind: kindOf(pathname, body) },
      (bytes) => (pieces.push(bytes), wake()),
      (reason) => ((why ??= reason), wake()),
    );
    const stop = () => {
      why = signal.reason;
      pieces.length = 0;
      over.close();
      wake();
    };
    signal?.addEventListener("abort", stop);
    const close = () => {
      signal?.removeEventListener("abort", stop);
      over.close();
    };
    const said = new Said(async () => {
      while (!pieces.length && !why) await new Promise((said) => (wake = said));
      if (!pieces.length) throw why;
      return pieces.shift();
    });
    try {
      over.send(new TextEncoder().encode(head));
      over.send(body);
      return await said.answer(close);
    } catch (e) {
      close();
      throw e;
    }
  };

  /**
   * See what a Session did and does, until it has nothing more to do, also while the connection
   * comes and goes. `cursor` is where an earlier follower had come to.
   */
  async *follow(session, { cursor } = {}) {
    await load();
    const follower = new Follower(session, cursor);
    try {
      for (let lost = 0; ; lost++) {
        const queue = [];
        let wake = () => {};
        const heard = (told) => (queue.push(told), wake());
        let over;
        try {
          over = await this.#connect(
            BULK,
            () => (made(() => follower.connect()), follower),
            heard,
            (why) => heard(why.passes ? JSON.parse(follower.lost()) : { error: why }),
          );
        } catch (e) {
          if (!e.passes) throw e;
          queue.push({ is: "again" });
        }
        try {
          for (let ended = false; !ended; ) {
            while (!queue.length) await new Promise((said) => (wake = said));
            const { is, seen, cursor, error } = queue.shift();
            if (error) throw new SeiError(error);
            ended = is !== "seen";
            if (seen) {
              lost = 0;
              yield { ...seen, cursor: cursor ?? undefined };
            }
            if (is === "end") return;
          }
        } finally {
          over?.close();
        }
        await sleep(backoff(lost));
      }
    } finally {
      follower.free();
    }
  }

  /** Close the connection for requests. The next request opens one again. */
  async close() {
    const open = await this.#link?.catch(() => {});
    open?.over.close();
    this.#lost(Object.assign(gone("the connection was closed"), { passes: false }));
  }
}
