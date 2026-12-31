-- What the Spaces that were active in the last 28 days used, and how they took what Bots suggested.
-- `median_accepted` gives each Space one voice, and is empty if nobody decided anything.
WITH e AS (
    SELECT uuid, any(event) AS name, any(distinct_id) AS space,
        any(JSONExtractString(properties, 'surface')) AS surface
    FROM events
    WHERE timestamp >= addDays(today(), -28)
    GROUP BY uuid
),
s AS (
    SELECT space,
        countIf(surface = 'device' OR name = 'remote_action_completed') AS remote,
        countIf(name = 'patrol_enabled') AS patrols,
        countIf(name = 'follow_up_requested') AS follow_ups,
        countIf(name = 'worker_connected') AS workers,
        countIf(name = 'plugin_enabled') AS plugins,
        countIf(name = 'suggestion_accepted') AS accepted,
        countIf(name = 'suggestion_rejected') AS rejected
    FROM e
    GROUP BY space
)
SELECT count() AS spaces,
    countIf(remote > 0) AS acted_from_a_device,
    countIf(patrols > 0) AS set_up_a_patrol,
    countIf(follow_ups > 0) AS asked_to_follow_up,
    countIf(workers > 0) AS connected_a_worker,
    countIf(plugins > 0) AS enabled_a_plugin,
    countIf(accepted + rejected > 0) AS decided_on_suggestions,
    sum(accepted) AS suggestions_accepted,
    sum(rejected) AS suggestions_rejected,
    if(countIf(accepted + rejected > 0) = 0, NULL, round(quantileIf(0.5)(accepted / greatest(accepted + rejected, 1), accepted + rejected > 0), 2)) AS median_accepted
FROM s
LIMIT 1
