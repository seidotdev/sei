-- Erasing used to take a version of a result away without a trace, so an older one could be taken for
-- the newest and its number be given out again. Where something was erased in the Session of a Task,
-- nobody can tell any more which version was the newest. Those stay readable for the user and are
-- neither shared nor corrected.
UPDATE work_items SET artifacts_json=(
    SELECT json_group_array(iif(e.value->>'$.state'='rejected',json(e.value),json_set(e.value,'$.state','unknown')) ORDER BY e.key)
    FROM json_each(work_items.artifacts_json) e)
WHERE artifacts_json IS NOT NULL AND bound_agent_id IN (
    SELECT response_json->>'$.scope.writer' FROM rpc_idempotency_receipts
    WHERE kind='purge_outbox' AND response_json->>'$.scope.kind'='event');
