-- Of the Spaces that are old enough for it, how many did something exactly 1, 7 and 30 days after they
-- began: anything at all, or something that a person did.
WITH e AS (
    SELECT uuid, any(event) AS name, any(timestamp) AS at, any(distinct_id) AS space,
        any(JSONExtractString(properties, 'surface')) AS surface
    FROM events
    GROUP BY uuid
),
born AS (SELECT space, toDate(min(at)) AS since FROM e WHERE name = 'space_created' GROUP BY space),
days AS (
    SELECT e.space AS space, any(born.since) AS since, dateDiff('day', born.since, toDate(e.at)) AS n,
        countIf(e.name = 'space_daily' OR e.surface <> '') AS active,
        countIf(e.surface <> '') AS person
    FROM e INNER JOIN born ON e.space = born.space
    GROUP BY e.space, n
)
SELECT toStartOfWeek(since, 1) AS week,
    uniqExactIf(space, since < addDays(today(), -1)) AS old_enough_1,
    uniqExactIf(space, since < addDays(today(), -1) AND n = 1 AND active > 0) AS active_1,
    uniqExactIf(space, since < addDays(today(), -1) AND n = 1 AND person > 0) AS person_1,
    uniqExactIf(space, since < addDays(today(), -7)) AS old_enough_7,
    uniqExactIf(space, since < addDays(today(), -7) AND n = 7 AND active > 0) AS active_7,
    uniqExactIf(space, since < addDays(today(), -7) AND n = 7 AND person > 0) AS person_7,
    uniqExactIf(space, since < addDays(today(), -30)) AS old_enough_30,
    uniqExactIf(space, since < addDays(today(), -30) AND n = 30 AND active > 0) AS active_30,
    uniqExactIf(space, since < addDays(today(), -30) AND n = 30 AND person > 0) AS person_30
FROM days
GROUP BY week
ORDER BY week
LIMIT 200
