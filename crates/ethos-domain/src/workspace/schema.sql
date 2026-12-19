CREATE TABLE workspace_meta (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    workspace_id TEXT NOT NULL
);
CREATE TABLE sessions (
    id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 0),
    active_turn_id TEXT,
    FOREIGN KEY (id, active_turn_id) REFERENCES turns(session_id, id)
);
CREATE INDEX sessions_by_project_id ON sessions(project_id, id);

CREATE TABLE turns (
    id TEXT NOT NULL PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    idempotency_key TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    agent_definition_json TEXT NOT NULL CHECK (json_valid(agent_definition_json)),
    agent_revision TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    model_name TEXT NOT NULL,
    connection_json TEXT NOT NULL CHECK (json_valid(connection_json)),
    state TEXT NOT NULL CHECK (state IN (
        'queued', 'preparing', 'streaming', 'completed', 'failed', 'cancelled', 'interrupted'
    )),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    terminal_cause TEXT,
    UNIQUE (session_id, id),
    UNIQUE (session_id, idempotency_key)
);
CREATE UNIQUE INDEX one_active_turn_per_session ON turns(session_id)
    WHERE state IN ('queued', 'preparing', 'streaming');

CREATE TABLE session_events (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    sequence INTEGER NOT NULL CHECK (sequence > 0),
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL CHECK (json_valid(payload_json)),
    created_at TEXT NOT NULL,
    turn_id TEXT,
    PRIMARY KEY (session_id, sequence),
    FOREIGN KEY (session_id, turn_id) REFERENCES turns(session_id, id)
);
CREATE INDEX session_events_by_turn ON session_events(session_id, turn_id, sequence);
CREATE UNIQUE INDEX original_input_per_turn ON session_events(turn_id)
    WHERE kind = 'user_input_original' AND turn_id IS NOT NULL;

CREATE TABLE model_requests (
    id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL,
    session_id TEXT REFERENCES sessions(id),
    turn_id TEXT,
    purpose TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    model_name TEXT NOT NULL,
    api_surface TEXT NOT NULL,
    state TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    failure_code TEXT,
    finish_reason TEXT,
    metadata_revision TEXT,
    metadata_source TEXT,
    price_json TEXT CHECK (json_valid(price_json)),
    input_tokens_estimate INTEGER CHECK (input_tokens_estimate >= 0),
    output_tokens_estimate INTEGER CHECK (output_tokens_estimate >= 0),
    input_tokens INTEGER CHECK (input_tokens >= 0),
    output_tokens INTEGER CHECK (output_tokens >= 0),
    cached_input_tokens INTEGER CHECK (cached_input_tokens >= 0),
    reasoning_output_tokens INTEGER CHECK (reasoning_output_tokens >= 0),
    estimated_cost_usd REAL CHECK (estimated_cost_usd >= 0),
    cost_basis TEXT NOT NULL DEFAULT 'unknown' CHECK (cost_basis IN (
        'provider_usage', 'estimated_usage', 'partial', 'unknown'
    )),
    pricing_qualifiers_json TEXT CHECK (json_valid(pricing_qualifiers_json)),
    UNIQUE (id, turn_id),
    CHECK (turn_id IS NULL OR session_id IS NOT NULL),
    FOREIGN KEY (session_id, turn_id) REFERENCES turns(session_id, id)
);
CREATE INDEX model_requests_by_turn ON model_requests(turn_id, started_at, id);

CREATE TABLE context_snapshots (
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES model_requests(id),
    turn_id TEXT,
    sources_json TEXT NOT NULL CHECK (json_valid(sources_json)),
    outbound_request_json TEXT NOT NULL CHECK (json_valid(outbound_request_json)),
    budget_json TEXT NOT NULL CHECK (json_valid(budget_json)),
    FOREIGN KEY (request_id, turn_id) REFERENCES model_requests(id, turn_id)
);
