-- How runs ended in the last 28 days, by version and harness. `spaces_with_faults` over `spaces` is the
-- share of Spaces that had one, however many runs each has. A fault is the machine or the provider,
-- and a failure is the work itself. This is from the totals of each Space and day, which have all runs
-- in them: never add `run_daily` to it. A run that goes on is `open` on each day until its last one.
WITH d AS (
    SELECT uuid, any(distinct_id) AS space, any(JSONExtractString(properties, 'version')) AS version,
        any(JSONExtractKeysAndValues(properties, 'runs', 'Int64')) AS runs
    FROM events
    WHERE event = 'space_daily' AND timestamp >= addDays(today(), -28)
    GROUP BY uuid
),
r AS (
    SELECT space, version, arrayJoin(runs) AS one,
        splitByChar('.', tupleElement(one, 1)) AS what, tupleElement(one, 2) AS n
    FROM d
)
SELECT version, what[1] AS harness,
    uniqExact(space) AS spaces,
    uniqExactIf(space, what[2] = 'faulted') AS spaces_with_faults,
    uniqExactIf(space, what[2] = 'failed') AS spaces_with_failures,
    sumIf(n, what[2] NOT IN ('open', 'skipped')) AS ended,
    sumIf(n, what[2] = 'completed') AS completed,
    sumIf(n, what[2] = 'failed') AS failed,
    sumIf(n, what[2] = 'faulted') AS faulted,
    sumIf(n, what[2] = 'cancelled') AS cancelled
FROM r
GROUP BY version, harness
ORDER BY spaces DESC, version, harness
LIMIT 200
