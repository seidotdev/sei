-- Until now every Goal needed a review. Of those that are still open nobody knows whether their user
-- counted on that, so they keep it until a person says otherwise.
UPDATE work_items SET plan_artifact_json=json_set(coalesce(plan_artifact_json,'{}'),'$.review',json('true'),'$.review_from','earlier')
WHERE kind='goal' AND lifecycle IN ('open','completing') AND coalesce(plan_artifact_json->>'$.review',0)=0;
