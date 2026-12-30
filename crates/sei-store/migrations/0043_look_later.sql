-- An event counts by when it happened, if the service says that, and else by when it came.
DROP TRIGGER trg_duties_event;
CREATE TRIGGER trg_duties_event AFTER UPDATE OF response_json ON rpc_idempotency_receipts
WHEN NEW.kind='webhook_replay' AND NEW.method='channel.message' AND NEW.response_json IS NOT NULL
  AND NEW.response_json->'$.again' IS NULL
BEGIN
    UPDATE coordination_duties SET
        matched_at=coalesce(NEW.response_json->>'$.happened',NEW.response_json->>'$.at'),
        watch_json=json_set(iif(status='fulfilled',json_set(watch_json,'$.told',fulfillment_ref),watch_json),
            '$.came',json_object('at',NEW.response_json->>'$.at','happened',NEW.response_json->>'$.happened','result',NEW.response_json->>'$.result')),
        next_delivery_at=iif(status='awaiting_fulfillment',next_delivery_at,strftime('%Y-%m-%dT%H:%M:%fZ','now')),
        status=iif(status='awaiting_fulfillment',status,'watching_batch'),
        fulfillment_kind=NULL, fulfillment_ref=NULL
    WHERE duty_kind='follow_up' AND matched_at IS NULL AND suspended_reason IS NULL
      AND (status='watching_batch' OR (status='awaiting_fulfillment' AND read_at IS NULL)
        -- The user was told that it did not happen, or that nobody knows.
        OR (status='fulfilled' AND fulfillment_kind='summary' AND origin_kind IN ('owner','device')
          AND NOT EXISTS(SELECT 1 FROM coordination_duties o WHERE o.watch_key=coordination_duties.watch_key AND o.duty_kind='follow_up'
            AND o.status IN ('watching_batch','awaiting_fulfillment','escalated'))))
      AND watch_json->>'$.condition.channel'=NEW.caller_key
      AND watch_json->>'$.condition.thread'=NEW.response_json->>'$.thread'
      AND watch_json->>'$.condition.event'=NEW.response_json->>'$.kind'
      AND coalesce(watch_json->>'$.condition.result'=NEW.response_json->>'$.result',watch_json->>'$.condition.result' IS NULL)
      AND julianday(coalesce(NEW.response_json->>'$.happened',NEW.response_json->>'$.at'))
        BETWEEN julianday(watch_json->>'$.condition.since') AND julianday(watch_json->>'$.until');
END;

-- Of work that is closed only what the user asked to be told of is still owed.
DROP TRIGGER trg_work_items_duty_clock;
CREATE TRIGGER trg_work_items_duty_clock AFTER UPDATE OF lifecycle, estop_at ON work_items
BEGIN
    UPDATE coordination_duties SET matched_at=NEW.updated_at, next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
    WHERE NEW.lifecycle='completed' AND work_item_id=NEW.id AND duty_kind='follow_up'
      AND status='watching_batch' AND matched_at IS NULL AND watch_json->>'$.condition.kind'='completed'
      AND julianday(NEW.updated_at)<=julianday(watch_json->>'$.until');
    -- Settle the race between a matching event and closing its Task before the next scheduler tick.
    UPDATE coordination_duties SET status='awaiting_fulfillment', wake_reason='follow_up_hit',
        woken_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'), left_ms=30*60*1000,
        next_delivery_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'), updated_at=NEW.updated_at
    WHERE NEW.lifecycle IN ('completed','archived') AND work_item_id=NEW.id AND duty_kind='follow_up'
      AND status='watching_batch' AND matched_at IS NOT NULL AND suspended_reason IS NULL;
    UPDATE coordination_duties SET status='cancelled', updated_at=NEW.updated_at
    WHERE NEW.lifecycle IN ('completed','archived') AND work_item_id=NEW.id
      AND status IN ('watching_batch','awaiting_fulfillment','escalated')
      AND (duty_kind IN ('batch_fanin','exception') OR
        (duty_kind='follow_up' AND origin_kind NOT IN ('owner','device') AND matched_at IS NULL
         AND (woken_at IS NULL AND (status='escalated' OR next_delivery_at>strftime('%Y-%m-%dT%H:%M:%fZ','now')))));
    UPDATE duty_clocks SET look=1;
END;
