# The service that takes product telemetry

A Cloudflare Worker between the Spaces and the analysis. It checks who sends, throws out every event that [the contract](../../crates/sei-store/src/sqlite/telemetry.json) does not allow, puts numbers of its own in place of those that it got, and passes the rest on while the request waits. The Spaces check the same contract before they send. [What Sei shares](../../docs/guide/security.md) is described for users.

No event is stored or logged here. The database has one row for each registration (its public key, its number at the analysis, the last batch and the last day), how much of the billing period is used, and how many events were not taken on a day and why.

## Try it

```sh
node --test                 # needs Node 24
npm ci && npx wrangler d1 migrations apply DB --local && npx wrangler dev
```

`.dev.vars` has the secrets for that, and an `ANALYSIS_URL` that is not the real one.

## Set it up

1. At PostHog, in its US region: make one project for this alone, on a paid plan, and set its events retention to 2 years. The free plan keeps them for one year. Set its time zone to UTC. In its settings, turn off person profiles, session replay, autocapture and heatmaps, and turn on *Discard client IP data*. Set a billing limit for product analytics, and let its warnings arrive at an address that somebody reads.
2. Set `BILLING_DAY` and `MONTH_EVENTS` in `wrangler.toml`. `MONTH_EVENTS` has to be lower than what the billing limit allows, because counting there lags and what goes over it is lost.
3. `npx wrangler d1 create sei-telemetry`, put its ID in `wrangler.toml`, then `npx wrangler d1 migrations apply DB --remote`.
4. `npx wrangler secret put ALIAS_KEY` with 32 random bytes, and `ANALYSIS_TOKEN` with the project token. Keep a copy of `ALIAS_KEY`: without it, all Spaces look new from then on.
5. `npx wrangler deploy`.
6. Send an event from a Space of your own and **look it up at the analysis**. A token of no project is answered like the right one, and nothing is kept. Look at which headers and properties were added on the way too.
7. In the zone, keep request logs off, or without addresses.

## Run it

| To | Do |
|---|---|
| Stop one Space | `UPDATE registrations SET revoked_at=datetime('now') WHERE space='<its distinct ID at the analysis>'`. It stops sending and does not come back under that number. |
| See what is missing from the figures | `SELECT date(day*86400,'unixepoch'),what,events FROM counts`. `later` comes in the next days or the next period, `over_budget`, `over_quota` and `drop_…` never. |
| Go on after the analysis said that it is full | Raise the limit there and `MONTH_EVENTS` here, then `UPDATE budget SET closed=0`. |
| Delete what a Space sent | Its owner names the `number` of `sei telemetry status`. The distinct ID at the analysis is what `ALIAS_KEY=… node -e 'import("./index.js").then(async (it) => console.log(await it.alias(process.env, process.argv[1], "space", "")))' <number>` says. Delete the events with it there, and its row in `registrations` |
| Change the analysis | Another `forward` in `index.js`. No Space notices. |
| Change `ALIAS_KEY` | Do not, unless it got out. Every Space and its work gets new numbers, so nothing is linked across that day. Delete `registrations` too, and note the day at the analysis. |

## Ask it

[`analysis`](analysis) has one question in each file. Save each as an SQL insight and put them on one dashboard. The time zone of the project has to be UTC, as the days of the totals are.

| Question | Read it like this |
|---|---|
| [`funnel.sql`](analysis/funnel.sql) | How far one Task of each Space came. A step that few Spaces reach is where to look. |
| [`retention.sql`](analysis/retention.sql) | Who came back after 1, 7 and 30 days. Divide by `old_enough`, and not by all. |
| [`health.sql`](analysis/health.sql) | How many Spaces had a fault, by version and harness, and how runs ended. |
| [`adoption.sql`](analysis/adoption.sql) | What Spaces use, and how they take suggestions. |
| [`updates.sql`](analysis/updates.sql) | Which version Spaces went back from. |
| [`coverage.sql`](analysis/coverage.sql) | What is missing. **Look here first**: a gap is not a zero. Look at `counts` of the service too. |

A Space is not a person, and one person can have several. Only Spaces that share something are in it, and an installation that never starts is not. So this shows where to look. It decides nothing: no release goes further, and nobody is charged or allowed anything, because of it.

`CLICKHOUSE="docker run -i --rm clickhouse/clickhouse-server:26.8 clickhouse local" node --test` asks each question of a sample with known answers.

## How much it takes

- An event is about 350 bytes on its way to the analysis. A request with 50 of them is far below every limit.
- A request with events is one update of a registration and two writes of the budget, and one more for each reason that something was left out.
- Each day frees a part of what runs can take in the period, so what waited does not take it all on the first day. With `MONTH_EVENTS = 900000` and `RUNS_SHARE = 0.6`, that is about 18000 runs on a day, of all Spaces together.
- `limit` counts in each place of Cloudflare by itself, and roughly. It holds up floods and is not a budget. The budget is in the database, and what cannot be counted there is not passed on.
