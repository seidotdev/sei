-- What an agent elsewhere asked the application for, a tool or an answer, is an action towards the
-- outside like any other. These find those of one Session, and one that is equal to another.
CREATE INDEX effect_receipts_calls ON effect_receipts(agent_id) WHERE action='client_call';
CREATE INDEX effect_receipts_same_call ON effect_receipts(request_sha256) WHERE action='client_call';
