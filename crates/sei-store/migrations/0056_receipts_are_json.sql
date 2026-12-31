-- The ID of a new workspace was kept as it is, in a column of JSON. Whatever looked for something in
-- the receipts, such as a purge, could fail on it.
UPDATE rpc_idempotency_receipts SET response_json=json_quote(response_json) WHERE NOT json_valid(response_json);
