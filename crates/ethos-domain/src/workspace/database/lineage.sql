-- Start with attempts made by this turn and the summaries in its saved traces.
-- Follow parent links only, so a later replacement cannot rewrite an older view.
WITH RECURSIVE lineage(id) AS (
    SELECT id FROM model_requests WHERE session_id = ?1 AND turn_id = ?2
    UNION
    SELECT json_extract(source.value, '$.id')
    FROM model_requests r
    JOIN context_snapshots c ON c.request_id = r.id AND c.turn_id = r.turn_id,
         json_each(c.sources_json) source
    WHERE r.session_id = ?1 AND r.turn_id = ?2
      AND source.type = 'object' AND json_extract(source.value, '$.kind') = 'summary'
    UNION
    SELECT parent.value FROM lineage l
    JOIN context_summaries s ON s.request_id = l.id AND s.session_id = ?1,
         json_each(s.parent_ids_json) parent
)
SELECT s.request_id, s.first_sequence, s.last_sequence, s.source_ids_json, s.parent_ids_json,
       s.prompt_revision, s.before_tokens, s.after_tokens, r.provider_id, r.model_name, r.ended_at
FROM lineage l JOIN context_summaries s ON s.request_id = l.id
JOIN model_requests r ON r.id = s.request_id AND r.session_id = s.session_id
WHERE s.session_id = ?1
ORDER BY s.rowid
