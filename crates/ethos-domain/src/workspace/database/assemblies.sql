-- Unchanged assemblies share the exact outbound body in context_snapshots.
CREATE TABLE IF NOT EXISTS context_assemblies (
    request_id TEXT NOT NULL PRIMARY KEY REFERENCES context_snapshots(request_id),
    assembled_request_json TEXT NOT NULL CHECK (json_valid(assembled_request_json))
);
