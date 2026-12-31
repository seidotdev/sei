-- How far the Spaces of a week came in their first 30 days. What a Space did with one Task is never put
-- together with what it did with another: `accepted` and `delivered` are about a Task of which a run was
-- completed. A week in which not all of them are 30 days old yet is not `over`.
WITH e AS (
    SELECT uuid, any(event) AS name, any(timestamp) AS at, any(distinct_id) AS space,
        any(JSONExtractString(properties, 'task')) AS task,
        any(JSONExtractString(properties, 'outcome')) AS outcome
    FROM events
    WHERE event IN ('space_created', 'project_added', 'session_started', 'task_created', 'run_daily', 'task_accepted', 'delivery_completed')
    GROUP BY uuid
),
born AS (SELECT space, min(at) AS since FROM e WHERE name = 'space_created' GROUP BY space),
tasks AS (
    SELECT e.space AS space, e.task AS task, any(born.since) AS since,
        countIf(e.name = 'project_added') AS projects,
        countIf(e.name IN ('session_started', 'task_created', 'run_daily')) AS began,
        countIf(e.name = 'run_daily' AND e.outcome = 'completed') AS completed,
        countIf(e.name = 'task_accepted') AS accepted,
        countIf(e.name = 'delivery_completed') AS delivered
    FROM e INNER JOIN born ON e.space = born.space
    WHERE dateDiff('day', toDate(born.since), toDate(e.at)) BETWEEN 0 AND 30
    GROUP BY e.space, e.task
)
SELECT toStartOfWeek(since, 1) AS week,
    uniqExact(space) AS spaces,
    uniqExactIf(space, projects > 0) AS added_a_project,
    uniqExactIf(space, began > 0) AS began_work,
    uniqExactIf(space, task <> '' AND completed > 0) AS completed_a_run,
    uniqExactIf(space, task <> '' AND completed > 0 AND accepted > 0) AS accepted_that_task,
    uniqExactIf(space, task <> '' AND completed > 0 AND delivered > 0) AS delivered_that_task,
    max(toDate(since)) < addDays(today(), -30) AS over
FROM tasks
GROUP BY week
ORDER BY week
LIMIT 200
