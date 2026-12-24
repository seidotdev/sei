// The WebSocket around the shared protocol core. Nothing here can read what it carries.
import init, { Follower, Link, addresses, backoff, invited, learned } from "./core.js";

/** How long a Space may take to prove who it is. */
const HANDSHAKE = 5000;
/** A relay can lose the first message. */
const RESEND = 1000;
/** Better addresses start this much earlier. */
const HEAD_START = 250;
/** How long a connection for HTTP is used again. The Space lets go of it later. */
const KEPT = 15000;
const MOST_KEPT = 4;
/** How often a request with a key is asked again after its connection was lost. */
const TRIES = 5;

let loading;

/** Load the core. Only needed where it does not lie next to this file, and before anything else. */
export function load(source) {
  return (loading ??= init(source && { module_or_path: source }));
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
function made(call) {
  try {
    return call();
  } catch (e) {
    throw typeof e === "string" ? new SeiError(JSON.parse(e)) : e;
  }
}

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** A key for one change. The same change asked for again with it is made once. */
export const newKey = () => crypto.randomUUID();

/** The first of the addresses that opens. */
async function open(urls) {
  const tried = [];
  let found;
  const tries = urls.map(async (url, i) => {
    await sleep(i * HEAD_START);
    if (found) throw gone("another one was faster");
    const ws = new WebSocket(url);
    tried.push(ws);
    ws.binaryType = "arraybuffer";
    await new Promise((opened, failed) => {
      ws.onopen = opened;
      ws.onerror = ws.onclose = failed;
      setTimeout(failed, HANDSHAKE);
    });
    return (found ??= { ws, url });
  });
  try {
    return await Promise.any(tries);
  } catch {
    throw gone("no address of the Space answers");
  } finally {
    for (const ws of tried) if (ws !== found?.ws) ws.close();
  }
}

/**
 * Connect `machine()` to the Space, and hand on what its messages lead to. Resolves once it is
 * open, or paired. `heard` gets everything after that, and `lost` why it ended, unless this side
 * closed it.
 */
async function connect(known, machine, heard, lost) {
  const urls = JSON.parse(made(() => addresses(known)));
  let why = gone("no address of the Space is known");
  while (urls.length) {
    const { ws, url } = await open(urls);
    try {
      return await greet(ws, made(machine), heard, lost);
    } catch (e) {
      ws.close();
      // What holds on every way. Anything else can be another Space at the same address.
      if (e.code === "DEVICE_REVOKED") throw e;
      why = e;
      urls.splice(urls.indexOf(url), 1);
    }
  }
  throw why;
}

function greet(ws, machine, heard, lost) {
  return new Promise((opened, failed) => {
    const flush = () => {
      for (let message; (message = machine.outgoing()); ) ws.send(message);
    };
    const repeat = setInterval(() => (machine.repeat(), flush()), RESEND);
    const late = setTimeout(() => end(gone("the Space did not answer in time")), HANDSHAKE);
    let greeting = true;
    let over = false;
    const close = () => {
      over = true;
      clearInterval(repeat);
      clearTimeout(late);
      ws.close();
    };
    const end = (why) => {
      if (over) return;
      close();
      if (greeting) failed(why);
      else lost(why);
    };
    ws.onmessage = ({ data }) => {
      if (over) return;
      let told;
      try {
        told = made(() => machine.take(new Uint8Array(data)));
        flush();
      } catch (e) {
        return end(e);
      }
      if (!told) return;
      told = JSON.parse(told);
      if (greeting && told.is === "stop") return end(new SeiError(told.error));
      if (greeting && told.is === "again") return end(gone("the Space did not let this in"));
      if (greeting) {
        greeting = false;
        clearInterval(repeat);
        clearTimeout(late);
        opened([told, { flush, close }]);
      } else heard(told);
    };
    ws.onclose = ws.onerror = () => end(gone("the connection was lost"));
    flush();
  });
}

/**
 * Answer an invitation. Gives the text to keep for {@link SeiClient}: it holds a private key, so
 * keep it where only this page can read it.
 */
export async function pair(invitation, { label = "Browser" } = {}) {
  await load();
  const known = made(() => invited(invitation));
  const nothing = () => {};
  const [, wire] = await connect(
    known,
    () => Link.pair(known, invitation, label),
    nothing,
    nothing,
  );
  wire.close();
  return known;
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

  /** `close` gets whether the answer was read to its end, so that another one can follow. */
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
          close(headers.get("connection") !== "close" && !this.#held.length);
        } catch (e) {
          to.error(e);
          close(false);
        }
      },
      cancel: () => close(false),
    });
    const empty = status === 204 || status === 304;
    if (empty) close(false);
    return new Response(empty ? null : body, { status, headers });
  }
}

/** A Space this browser is paired with. */
export class SeiClient {
  #known;
  #changed;
  #link;
  #waiting = new Map();
  #kept = [];

  /** `changed` gets the text to keep from then on, when the Space can be found elsewhere. */
  constructor(known, { changed = () => {} } = {}) {
    this.#known = known;
    this.#changed = changed;
  }

  /** Whether the Space is somewhere else now. */
  #learn(ready) {
    const { known, moved } = JSON.parse(made(() => learned(this.#known, JSON.stringify(ready))));
    if (known !== this.#known) this.#changed((this.#known = known));
    return moved;
  }

  async #connect(machine, heard, lost) {
    await load();
    // More moves than that were not made while this page was away.
    for (let i = 0; i < 8; i++) {
      const [told, wire] = await connect(this.#known, () => machine(this.#known), heard, lost);
      if (!this.#learn(told.ready)) return wire;
      wire.close();
    }
    throw gone("the Space moves around");
  }

  /** The one connection for requests. */
  #open() {
    return (this.#link ??= (async () => {
      let link;
      const wire = await this.#connect(
        (known) => (link = new Link(known)),
        ({ is, id, result, error }) => {
          const waiting = this.#waiting.get(id);
          this.#waiting.delete(id);
          if (is === "done") waiting?.done(result);
          else waiting?.failed(new SeiError(error));
        },
        (why) => this.#lost(why),
      );
      return { link, wire };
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
        const { link, wire } = await this.#open();
        return await new Promise((done, failed) => {
          const id = made(() => link.ask(method, JSON.stringify(params), key));
          this.#waiting.set(id, { done, failed });
          wire.flush();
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
   * twice. Requests made at the same time never wait for each other: each has a connection to
   * itself until its answer was read to the end.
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
    const kind = sent.headers.get("content-type");
    if (kind && !headers.has("content-type")) headers.set("content-type", kind);
    const body = new Uint8Array(await sent.arrayBuffer());
    headers.set("host", "sei");
    headers.set("content-length", String(body.length));
    const method = (init.method ?? "GET").toUpperCase();
    if (!/^[A-Z]+$/.test(method)) throw new TypeError("this is no HTTP method");
    const lines = [...headers].map(([name, value]) => `${name}: ${value}\r\n`).join("");
    const head = `${method} ${pathname}${search} HTTP/1.1\r\n${lines}\r\n`;

    const line = this.#line() ?? (await this.#dial());
    const stop = () => line.end(signal.reason);
    signal?.addEventListener("abort", stop);
    const close = (again) => {
      signal?.removeEventListener("abort", stop);
      if (!again || this.#kept.length >= MOST_KEPT) return line.end();
      line.since = Date.now();
      this.#kept.push(line);
      const later = setTimeout(() => {
        // Not if it was used meanwhile.
        if (!this.#kept.includes(line) || Date.now() - line.since < KEPT) return;
        this.#kept.splice(this.#kept.indexOf(line), 1);
        line.end();
      }, KEPT);
      // It keeps no program running.
      later.unref?.();
    };
    const said = new Said(() => line.more());
    try {
      signal?.throwIfAborted();
      line.send(new TextEncoder().encode(head));
      line.send(body);
      return await said.answer(close);
    } catch (e) {
      close(false);
      throw e;
    }
  };

  /** A connection that can be used again. */
  #line() {
    for (let line; (line = this.#kept.pop()); ) {
      if (!line.why && !line.pieces.length && Date.now() - line.since < KEPT) return line;
      line.end();
    }
  }

  /** A new connection for HTTP. */
  async #dial() {
    // This also learns where the Space is from now on.
    await this.#open();
    const line = {
      pieces: [],
      wake: () => {},
      async more() {
        while (!this.pieces.length && !this.why) await new Promise((said) => (this.wake = said));
        if (this.why?.aborted || !this.pieces.length) throw this.why.reason;
        return this.pieces.shift();
      },
      send(bytes) {
        made(() => link.send(bytes));
        wire.flush();
      },
      /** `reason` is why somebody gave up on it. */
      end(reason) {
        this.why ??= { aborted: reason !== undefined, reason: reason ?? gone("it was closed") };
        wire.close();
        this.wake();
      },
    };
    let link;
    const wire = await connect(
      this.#known,
      () => (link = Link.http(this.#known)),
      () => (line.pieces.push(link.bytes()), line.wake()),
      (reason) => ((line.why ??= { reason }), line.wake()),
    ).then(([, wire]) => wire);
    return line;
  }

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
        let wire;
        try {
          wire = await this.#connect(
            (known) => (follower.connect(known), follower),
            heard,
            () => heard(JSON.parse(follower.lost())),
          );
        } catch (e) {
          if (!e.passes) throw e;
          queue.push({ is: "again" });
        }
        try {
          for (let over = false; !over; ) {
            while (!queue.length) await new Promise((said) => (wake = said));
            const { is, seen, cursor, error } = queue.shift();
            if (error) throw new SeiError(error);
            over = is !== "seen";
            if (seen) {
              lost = 0;
              yield { ...seen, cursor: cursor ?? undefined };
            }
            if (is === "end") return;
          }
        } finally {
          wire?.close();
        }
        await sleep(backoff(lost));
      }
    } finally {
      follower.free();
    }
  }

  /** Close the connection for requests. The next request opens one again. */
  async close() {
    for (const line of this.#kept.splice(0)) line.end();
    const open = await this.#link?.catch(() => {});
    open?.wire.close();
    this.#lost(Object.assign(gone("the connection was closed"), { passes: false }));
  }
}
