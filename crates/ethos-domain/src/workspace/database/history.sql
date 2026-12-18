-- Keep the audit projection readable without loading large event bodies.
-- The expression matches the history query and counts decoded UTF-8 bytes.
CREATE INDEX IF NOT EXISTS session_history ON session_events(
    session_id, sequence, turn_id, kind, length(CAST(json_extract(payload_json, '$.text') AS BLOB))
) WHERE turn_id IS NOT NULL AND (
    kind IN ('user_input_original','user_input_effective','assistant_delta','assistant_final','provider_reasoning')
    OR (kind = 'turn_state' AND json_extract(payload_json, '$.state') = 'interrupted')
);
