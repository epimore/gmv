CREATE TABLE IF NOT EXISTS guard_live_analysis (
    task_id TEXT PRIMARY KEY,
    intent TEXT NOT NULL,
    closed INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_guard_live_analysis_recovery
    ON guard_live_analysis (closed, updated_at_ms, task_id);
