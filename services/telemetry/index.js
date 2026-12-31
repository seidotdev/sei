// Takes what the Spaces send about how Sei is used, throws out everything that the contract does not
// name, and passes the rest on. No event is stored here, and none is ever logged.
import contract from "../../crates/sei-store/src/sqlite/telemetry.json" with { type: "json" };

const MINUTE = 60_000;
const DAY = 24 * 60 * MINUTE;
/** What is older has waited too long, and the Space deletes it too. */
const KEPT_DAYS = 90;
/** Whoever sent nothing for so long registers again. */
const REGISTERED_DAYS = 730;
/** The most that one request may have. */
const BATCH = 50;
const LARGEST = 256 * 1024;

const answer = (status, body) =>
  Response.json(body, { status, headers: { "cache-control": "no-store" } });
const no = (status, error, more) => answer(status, { error, ...more });

export default {
  async fetch(request, env) {
    try {
      return await take(request, env);
    } catch {
      // Whatever it was, it may have an event in it.
      return no(503, "away", { retry_after: 300 });
    }
  },

  async scheduled(_event, env) {
    const old = Math.floor(Date.now() / DAY) - REGISTERED_DAYS;
    await env.DB.batch([
      env.DB.prepare("DELETE FROM registrations WHERE seen_day<?").bind(old),
      env.DB.prepare("DELETE FROM counts WHERE day<?").bind(old),
      env.DB.prepare("DELETE FROM budget WHERE period<?").bind(date(old * DAY)),
    ]);
  },
};

const PATHS = {
  "/v1/register": ["sei-telemetry-register-v1", register],
  "/v1/events": ["sei-telemetry-events-v1", events],
};

async function take(request, env) {
  const [purpose, does] = PATHS[new URL(request.url).pathname] ?? [];
  if (!does) return no(404, "path");
  if (request.method !== "POST") return no(405, "method");
  const signed = parsed(await whole(request));
  const body = signed && (await opened(signed, purpose));
  if (!body || body.v !== 1) return no(400, "request");
  const now = Date.now();
  if (!(Math.abs(body.at_ms - now) <= 5 * MINUTE)) return no(400, "clock", { now_ms: now });
  return does(env, signed.key, body, now, request.headers.get("cf-connecting-ip") ?? "");
}

/** The text of a request, or nothing if it is too long. */
async function whole(request) {
  let text = "";
  const decoder = new TextDecoder();
  for await (const part of request.body ?? []) {
    text += decoder.decode(part, { stream: true });
    if (text.length > LARGEST) return "";
  }
  return text;
}

function parsed(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

const bytes = (hex) => Uint8Array.from(hex.match(/../g), (byte) => Number.parseInt(byte, 16));
const isHex = (value, length) =>
  typeof value === "string" && value.length === length && /^[0-9a-f]+$/.test(value);

/** What is in `signed`, if its own key signed that for this purpose. */
async function opened(signed, purpose) {
  const { key, body, signature } = signed;
  if (!isHex(key, 64) || !isHex(signature, 128) || typeof body !== "string") return null;
  try {
    const by = await crypto.subtle.importKey("raw", bytes(key), "Ed25519", false, ["verify"]);
    const text = new TextEncoder().encode(`${purpose}\0${body}`);
    if (!(await crypto.subtle.verify("Ed25519", by, bytes(signature), text))) return null;
  } catch {
    return null;
  }
  return parsed(body);
}

/** What stands for this at the analysis. Only this service can say which is which. */
export async function alias(env, space, kind, id) {
  const secret = new TextEncoder().encode(env.ALIAS_KEY);
  const hmac = { name: "HMAC", hash: "SHA-256" };
  const key = await crypto.subtle.importKey("raw", secret, hmac, false, ["sign"]);
  const text = new TextEncoder().encode(`${space} ${kind} ${id}`);
  const hash = new Uint8Array(await crypto.subtle.sign("HMAC", key, text)).slice(0, 16);
  hash[6] = (hash[6] & 0x0f) | 0x40;
  hash[8] = (hash[8] & 0x3f) | 0x80;
  const hex = Array.from(hash, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return hex.replace(/^(.{8})(.{4})(.{4})(.{4})/, "$1-$2-$3-$4-");
}

async function register(env, key, body, now, from) {
  if (!isUuid(body.space) || !Array.isArray(body.after) || body.after.length > 32) {
    return no(400, "request");
  }
  // Many Spaces can be behind one address, so this only holds up who registers without end.
  // One line has a whole network of the longer addresses.
  const line = from.includes(":") ? from.split(":").slice(0, 4).join(":") : from;
  if (!(await env.REGISTER.limit({ key: line })).success) {
    return no(429, "often", { retry_after: 60 });
  }
  const space = await alias(env, body.space, "space", "");
  const day = Math.floor(now / DAY);
  const { results: known } = await env.DB.prepare(
    "SELECT space,key,revoked_at FROM registrations WHERE space=? OR key=?",
  )
    .bind(space, key)
    .all();
  if (known.some((row) => row.revoked_at)) return no(403, "revoked");
  const there = known.find((row) => row.space === space);
  if (there?.key === key) return answer(200, {});
  if (known.length > (there ? 1 : 0)) return no(409, "number");
  let done;
  if (there) {
    // Each key names the one after it, from the one that is known here up to the one that asks.
    let is = there.key;
    for (const link of body.after) {
      const says = link && (await opened(link, "sei-telemetry-goes-on-v1"));
      if (says && link.key === is && says.space === body.space) is = says.to;
    }
    if (is !== key) return no(409, "number");
    done = env.DB.prepare(
      "UPDATE registrations SET key=?,last_batch=0,seen_day=? WHERE space=? AND key=? AND revoked_at IS NULL",
    ).bind(key, day, space, there.key);
  } else {
    done = env.DB.prepare(
      "INSERT INTO registrations(space,key,seen_day) VALUES(?,?,?) ON CONFLICT DO NOTHING",
    ).bind(space, key, day);
  }
  // Somebody was faster. Asked again, it is clear what came of that.
  if ((await done.run()).meta.changes !== 1) return no(503, "away", { retry_after: 5 });
  return answer(200, {});
}

async function events(env, key, body, now) {
  const all = body.events;
  if (!Number.isSafeInteger(body.batch) || !Array.isArray(all) || all.length > BATCH) {
    return no(400, "request");
  }
  if (!(await env.EVENTS.limit({ key })).success) return no(429, "often", { retry_after: 60 });
  // The same request counts once: its number is taken before anything is done with it.
  const day = Math.floor(now / DAY);
  const of = await env.DB.prepare(
    `UPDATE registrations SET last_batch=?1,seen_day=?2 WHERE key=?3 AND last_batch<?1
     AND revoked_at IS NULL RETURNING space`,
  )
    .bind(body.batch, day, key)
    .first();
  if (!of) {
    const is = await env.DB.prepare("SELECT last_batch,revoked_at FROM registrations WHERE key=?")
      .bind(key)
      .first();
    if (!is) return no(401, "unknown");
    return is.revoked_at ? no(403, "revoked") : no(409, "batch", { last: is.last_batch });
  }

  const results = {};
  const counts = {};
  const count = (what, n = 1) => (counts[what] = (counts[what] ?? 0) + n);
  const good = [];
  const seen = new Set();
  const spaces = new Map();
  for (const event of all) {
    const id = event?.id;
    if (seen.has(id)) continue;
    let fits = allowed(event);
    if (fits) {
      if (!spaces.has(event.space)) {
        spaces.set(event.space, await alias(env, event.space, "space", ""));
      }
      const at = Date.parse(event.at);
      fits = spaces.get(event.space) === of.space && at <= now + DAY && at >= now - KEPT_DAYS * DAY;
    }
    if (fits) {
      good.push(event);
    } else {
      count("invalid");
      if (!isUuid(id)) continue;
      results[id] = "refused";
    }
    seen.add(id);
  }

  let until_ms;
  const runs = good.filter((event) => event.name === "run_daily");
  const others = good.filter((event) => event.name !== "run_daily");
  const sent = [];
  for (const [some, isRuns] of [
    [others, false],
    [runs, true],
  ]) {
    if (some.length === 0) continue;
    const until = await admit(env, some.length, isRuns, now);
    if (until === null) {
      sent.push(...some);
      continue;
    }
    // Runs can wait where they are. What people did would be told too late, so it is lost.
    if (isRuns) until_ms = until;
    count(isRuns ? "later" : "over_budget", some.length);
    for (const event of some) results[event.id] = isRuns ? "later" : "refused";
  }

  let retry_after;
  if (sent.length > 0) {
    const batch = await Promise.all(sent.map((event) => outgoing(env, event, of.space)));
    const said = await forward(env, batch, now);
    retry_after = said.retry_after;
    for (const [what, n] of Object.entries(said.counts)) count(what, n);
    Object.assign(results, said.results);
    if (said.closed) await close(env, now);
    // What was certainly not taken costs nothing.
    if (said.not_taken) {
      const back = sent.filter((event) => !said.results[event.id]);
      await admit(env, -back.length, false, now, -back.filter((e) => e.name === "run_daily").length);
    }
  }
  if (Object.keys(counts).length > 0) {
    await env.DB.batch(
      Object.entries(counts).map(([what, n]) =>
        env.DB.prepare(
          "INSERT INTO counts(day,what,events) VALUES(?1,?2,?3) ON CONFLICT DO UPDATE SET events=events+?3",
        ).bind(day, what, n),
      ),
    );
  }
  return answer(200, { results, until_ms, retry_after });
}

// ---- The contract, as the Spaces check it too

const isUuid = (value) =>
  typeof value === "string" &&
  /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(value);
const KINDS = {
  id: isUuid,
  version: (value) => value === "mixed" || /^\d{1,5}\.\d{1,5}\.\d{1,5}$/.test(value),
  time: (value) => /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/.test(value) && !Number.isNaN(Date.parse(value)),
};
const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const isCount = (rule, value) => Number.isSafeInteger(value) && value >= 0 && value <= rule.max;

function fits(rule, value) {
  if (Array.isArray(rule)) return rule.includes(value);
  if (typeof rule === "string") return typeof value === "string" && KINDS[rule](value);
  if (!rule.by) return isCount(rule, value);
  return (
    isObject(value) &&
    Object.entries(value).every(([of, n]) => {
      const parts = of.split(".");
      const named = parts.length === rule.by.length && rule.by.every((all, at) => all.includes(parts[at]));
      return named && isCount(rule, n);
    })
  );
}

/** Whether an event has nothing in it but what the contract names, with the values that it names. */
export function allowed(event) {
  if (!isObject(event)) return false;
  const { v, name, props, ...has } = event;
  const rules = Object.hasOwn(contract.props, name) ? contract.props[name] : null;
  const all = (has, rules) =>
    Object.entries(has).every(([field, value]) => Object.hasOwn(rules, field) && fits(rules[field], value));
  return (
    v === contract.v &&
    rules !== null &&
    isObject(props) &&
    all(has, contract.event) &&
    Object.keys(contract.event).every((field) => Object.hasOwn(has, field)) &&
    all(props, rules)
  );
}

/** An event with the numbers that stand for the Space and its work at the analysis. */
async function outgoing(env, event, space) {
  const rules = contract.props[event.name];
  const props = { ...event.props };
  for (const field of Object.keys(props)) {
    if (rules[field] !== "id") continue;
    const kind = field === "from" || field === "to" ? "goal" : field;
    props[field] = await alias(env, event.space, kind, props[field]);
  }
  const { id, name, at, version, os, arch } = event;
  return { id, name, at, space, props: { ...props, version, os, arch } };
}

// ---- What a billing period has room for

const date = (ms) => new Date(ms).toISOString().slice(0, 10);

/** The billing period that `now` is in. */
export function period(now, day) {
  const at = new Date(now);
  const start = (month) => Date.UTC(at.getUTCFullYear(), month, day);
  const month = at.getUTCMonth() - (at.getUTCDate() < day ? 1 : 0);
  return { from: start(month), to: start(month + 1) };
}

/**
 * Take room for `n` events, or for all of them say until when they have to wait. Runs have a share of
 * the period, of which each day frees a part, so that what waited does not take it all at once.
 */
async function admit(env, n, isRuns, now, backRuns = 0) {
  const { from, to } = period(now, Number(env.BILLING_DAY));
  const most = Number(env.MONTH_EVENTS);
  const share = most * Number(env.RUNS_SHARE);
  const free = Math.min(1, (Math.floor((now - from) / DAY) + 1) / ((to - from) / DAY));
  const runs = isRuns ? n : backRuns;
  const [, taken, is] = await env.DB.batch([
    env.DB.prepare("INSERT INTO budget(period) VALUES(?) ON CONFLICT DO NOTHING").bind(date(from)),
    env.DB.prepare(
      `UPDATE budget SET used=used+?2,runs=runs+?3 WHERE period=?1
       AND (?2<0 OR closed=0 AND used+?2<=?4 AND (?3=0 OR runs+?3<=?5))`,
    ).bind(date(from), n, runs, most, share * free),
    env.DB.prepare("SELECT used,runs,closed FROM budget WHERE period=?").bind(date(from)),
  ]);
  if (taken.meta.changes === 1) return null;
  const { used, runs: had, closed } = is.results[0];
  const isOver = closed || used + n > most || had + runs > share;
  // Not all of them at the same moment.
  const spread = Math.floor(Math.random() * 6 * 60 * MINUTE);
  return (isOver ? to : (Math.floor(now / DAY) + 1) * DAY) + spread;
}

const close = (env, now) =>
  env.DB.prepare("UPDATE budget SET closed=1 WHERE period=?")
    .bind(date(period(now, Number(env.BILLING_DAY)).from))
    .run();

// ---- The analysis. Another one needs another `forward`, and nothing in any Space.

/** What came of each event, by its ID: `taken`, `refused`, or nothing if it has to come again. */
async function forward(env, events, now) {
  const batch = events.map(({ id, name, at, space, props }) => ({
    event: name,
    uuid: id,
    distinct_id: space,
    timestamp: at,
    options: { process_person_profile: false, disable_skew_correction: true },
    properties: { ...props, $geoip_disable: true },
  }));
  const said = { results: {}, counts: {} };
  let status;
  let body;
  let wait;
  try {
    // A request of its own: nothing of who asked here goes along.
    const answer = await fetch(`${env.ANALYSIS_URL}/i/v1/analytics/events`, {
      method: "POST",
      redirect: "manual",
      signal: AbortSignal.timeout(10_000),
      headers: {
        authorization: `Bearer ${env.ANALYSIS_TOKEN}`,
        "content-type": "application/json",
        "user-agent": "sei-telemetry",
        "posthog-sdk-info": "sei-telemetry/1",
        "posthog-request-id": crypto.randomUUID(),
        "posthog-attempt": "1",
        "posthog-request-timestamp": new Date(now).toISOString(),
      },
      body: JSON.stringify({ created_at: new Date(now).toISOString(), batch }),
    });
    status = answer.status;
    wait = Number(answer.headers.get("retry-after"));
    body = parsed(await answer.text());
  } catch {
    // It may have arrived, so it stays counted.
    return { ...said, retry_after: 300, counts: { unanswered: batch.length } };
  }
  if (status === 402) {
    for (const { uuid } of batch) said.results[uuid] = "refused";
    return { ...said, closed: true, counts: { over_quota: batch.length } };
  }
  if (status !== 200 || !isObject(body?.results)) {
    const retry_after = Math.min(Math.max(wait || 300, 60), 6 * 60 * 60);
    return { ...said, retry_after, not_taken: true, counts: { [`status_${status}`]: batch.length } };
  }
  const count = (what) => (said.counts[what] = (said.counts[what] ?? 0) + 1);
  for (const { uuid } of batch) {
    const { result, details } = body.results[uuid] ?? { result: "retry" };
    const why = /^[a-z_]{1,60}$/.test(details) ? details : "other";
    if (result === "retry") {
      said.not_taken = true;
      said.retry_after = 300;
      count("retry");
    } else if (result === "drop") {
      said.results[uuid] = "refused";
      said.closed ||= why === "events_over_quota";
      count(`drop_${why}`);
    } else {
      said.results[uuid] = "taken";
      if (result !== "ok") count(`warning_${why}`);
    }
  }
  return said;
}
