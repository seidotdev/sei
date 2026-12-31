-- What came of updates in the last 90 days, by the versions that they were between.
WITH e AS (
    SELECT uuid, any(event) AS name, any(distinct_id) AS space,
        any(JSONExtractString(properties, 'from')) AS before,
        any(JSONExtractString(properties, 'version')) AS after
    FROM events
    WHERE event IN ('update_completed', 'update_rolled_back') AND timestamp >= addDays(today(), -90)
    GROUP BY uuid
)
SELECT if(name = 'update_completed', after, before) AS version,
    uniqExactIf(space, name = 'update_completed') AS spaces_updated_to_it,
    uniqExactIf(space, name = 'update_rolled_back') AS spaces_that_left_it
FROM e
GROUP BY version
ORDER BY version
LIMIT 200
