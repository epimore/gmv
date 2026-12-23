CREATE TABLE IF NOT EXISTS guard_live_analysis (
    task_id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin PRIMARY KEY,
    intent MEDIUMTEXT NOT NULL,
    closed TINYINT NOT NULL DEFAULT 0,
    updated_at_ms BIGINT NOT NULL,
    INDEX idx_guard_live_analysis_recovery (closed, updated_at_ms, task_id)
);
