CREATE TABLE IF NOT EXISTS guard_capture_operation (
    operation_key VARCHAR(64) PRIMARY KEY,
    operation_id VARCHAR(128) NOT NULL,
    source_kind VARCHAR(16) NOT NULL,
    device_id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
    channel_id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
    image_count BIGINT NOT NULL,
    interval_sec BIGINT NOT NULL,
    started_ms BIGINT NOT NULL,
    deadline_ms BIGINT NOT NULL,
    state VARCHAR(16) NOT NULL,
    result_body MEDIUMTEXT NULL,
    INDEX idx_capture_target (device_id, channel_id, state, deadline_ms),
    INDEX idx_capture_started (started_ms)
);

CREATE TABLE IF NOT EXISTS guard_capture_schedule (
    device_id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
    channel_id VARCHAR(128) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin NOT NULL,
    revision BIGINT NOT NULL,
    request_id VARCHAR(128) NOT NULL,
    enabled BIGINT NOT NULL,
    interval_sec BIGINT NOT NULL,
    next_ms BIGINT NOT NULL,
    last_ms BIGINT NOT NULL,
    last_state VARCHAR(32) NOT NULL,
    PRIMARY KEY (device_id, channel_id),
    INDEX idx_capture_due (enabled, next_ms)
);
