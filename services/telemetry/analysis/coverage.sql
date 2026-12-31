-- How much is missing from what is known of the runs of each day. The totals of the days say how many there
-- were, and `arrived` is how many told more about themselves. The others wait for room in the budget for up
-- to 90 days, went when a machine had no room, or belong to work that was erased. A day without any
-- totals is not a day without work: look at the counts of the service too.
WITH e AS (
    SELECT uuid, any(event) AS name, toDate(any(timestamp)) AS day, any(distinct_id) AS space,
        arraySum(arrayMap(one -> tupleElement(one, 2), any(JSONExtractKeysAndValues(properties, 'runs', 'Int64')))) AS runs,
        any(JSONExtractString(properties, 'usage')) AS usage
    FROM events
    WHERE event IN ('space_daily', 'run_daily') AND timestamp >= addDays(today(), -120)
    GROUP BY uuid
)
SELECT day,
    uniqExactIf(space, name = 'space_daily') AS spaces,
    sumIf(runs, name = 'space_daily') AS known,
    countIf(name = 'run_daily') AS arrived,
    greatest(known - arrived, 0) AS missing,
    day >= addDays(today(), -90) AS can_still_come,
    countIf(name = 'space_daily' AND usage <> 'reported') AS spaces_without_all_usage
FROM e
GROUP BY day
ORDER BY day
LIMIT 200
