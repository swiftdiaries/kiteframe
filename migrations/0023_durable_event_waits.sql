CREATE TABLE durable_event_waits (
    id UUID PRIMARY KEY,
    task_id UUID NOT NULL REFERENCES user_tasks(id),
    command_id UUID NOT NULL,
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL CHECK (configuration_version > 0),
    binding_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    correlation_paths JSONB NOT NULL CHECK (jsonb_typeof(correlation_paths) = 'array'),
    correlation_values JSONB NOT NULL CHECK (jsonb_typeof(correlation_values) = 'array'),
    after_cursor BIGINT NOT NULL CHECK (after_cursor >= 0),
    expected_task_revision BIGINT NOT NULL CHECK (expected_task_revision > 0),
    expected_command_revision BIGINT NOT NULL CHECK (expected_command_revision >= 0),
    state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'matched')),
    matched_event_cursor BIGINT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    matched_at TIMESTAMPTZ,
    UNIQUE (task_id, command_id),
    FOREIGN KEY (task_id, command_id) REFERENCES agent_commands(task_id, id),
    FOREIGN KEY (connector_id, configuration_version, binding_id)
        REFERENCES connector_event_bindings(connector_id, configuration_version, binding_id),
    CHECK (
        (state = 'active' AND matched_event_cursor IS NULL AND matched_at IS NULL)
        OR
        (state = 'matched' AND matched_event_cursor IS NOT NULL AND matched_at IS NOT NULL)
    )
);

CREATE INDEX durable_event_waits_active_binding_cursor
    ON durable_event_waits (
        connector_id,
        configuration_version,
        binding_id,
        after_cursor,
        created_at,
        id
    )
    WHERE state = 'active';
