-- A summary has the identity of the generation attempt that produced it.
CREATE TABLE IF NOT EXISTS context_summaries (
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES model_requests(id),
    session_id TEXT NOT NULL REFERENCES sessions(id),
    first_turn TEXT NOT NULL,
    last_turn TEXT NOT NULL,
    first_sequence INTEGER NOT NULL,
    last_sequence INTEGER NOT NULL CHECK(last_sequence >= first_sequence),
    text TEXT NOT NULL CHECK(length(trim(text)) > 0),
    prompt_revision TEXT NOT NULL,
    source_ids_json TEXT NOT NULL CHECK(json_type(source_ids_json) = 'array'),
    parent_ids_json TEXT NOT NULL CHECK(json_type(parent_ids_json) = 'array'),
    before_tokens INTEGER NOT NULL,
    after_tokens INTEGER NOT NULL CHECK(after_tokens > 0 AND after_tokens < before_tokens),
    superseded_by TEXT REFERENCES context_summaries(request_id),
    FOREIGN KEY (session_id, first_turn) REFERENCES turns(session_id, id),
    FOREIGN KEY (session_id, last_turn) REFERENCES turns(session_id, id),
    FOREIGN KEY (session_id, first_sequence) REFERENCES session_events(session_id, sequence),
    FOREIGN KEY (session_id, last_sequence) REFERENCES session_events(session_id, sequence)
);
CREATE INDEX IF NOT EXISTS active_summary_ranges ON context_summaries(session_id, first_sequence, last_sequence)
    WHERE superseded_by IS NULL;
