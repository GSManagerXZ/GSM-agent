CREATE TABLE tasks (
    enqueue_order INTEGER PRIMARY KEY,
    task_id TEXT NOT NULL UNIQUE,
    plugin_id TEXT NOT NULL,
    package_digest TEXT NOT NULL,
    plugin_version TEXT NOT NULL,
    action TEXT NOT NULL,
    request_id TEXT NOT NULL,
    input BLOB NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('queued', 'running', 'succeeded', 'failed', 'outcome_unknown', 'cancelled')),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    execution_version TEXT,
    generation TEXT,
    output BLOB,
    error TEXT,
    CHECK ((state IN ('queued', 'cancelled')) = (generation IS NULL)),
    CHECK ((generation IS NULL) = (execution_version IS NULL)),
    UNIQUE (plugin_id, action, request_id)
) STRICT;

-- SQLite 的普通索引末尾隐含 rowid，用于同一候选键内按提交顺序领取。
CREATE INDEX tasks_claim_idx ON tasks (plugin_id, package_digest, action) WHERE state = 'queued';
CREATE INDEX tasks_pending_idx ON tasks (state) WHERE state IN ('queued', 'running');
