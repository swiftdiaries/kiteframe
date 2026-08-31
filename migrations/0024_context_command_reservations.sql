CREATE TABLE context_command_reservations (
    id UUID PRIMARY KEY,
    task_id UUID NOT NULL REFERENCES user_tasks(id),
    command_id UUID NOT NULL,
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL CHECK (configuration_version > 0),
    configuration_digest TEXT NOT NULL,
    context_role_id TEXT NOT NULL,
    evidence_type TEXT NOT NULL,
    request_context_digest TEXT NOT NULL,
    context_definition_digest TEXT NOT NULL,
    subject_schema_digest TEXT NOT NULL,
    artifact_schema_digest TEXT NOT NULL,
    expected_task_revision BIGINT NOT NULL CHECK (expected_task_revision > 0),
    expected_command_revision BIGINT NOT NULL CHECK (expected_command_revision >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (task_id, command_id),
    FOREIGN KEY (task_id, command_id) REFERENCES agent_commands(task_id, id),
    FOREIGN KEY (connector_id, configuration_version, context_role_id, evidence_type)
        REFERENCES context_definitions(
            connector_id, configuration_version, role_id, evidence_type
        )
);

CREATE FUNCTION reject_context_command_reservation_mutation() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'context command reservations are immutable' USING ERRCODE = '55000';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER context_command_reservations_reject_update_delete
    BEFORE UPDATE OR DELETE ON context_command_reservations
    FOR EACH ROW EXECUTE FUNCTION reject_context_command_reservation_mutation();
