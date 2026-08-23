CREATE TABLE context_artifacts (
    id UUID PRIMARY KEY,
    task_id UUID NOT NULL REFERENCES user_tasks(id),
    command_id UUID NOT NULL,
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL CHECK (configuration_version > 0),
    context_role_id TEXT NOT NULL,
    evidence_type TEXT NOT NULL,
    context_definition_digest TEXT NOT NULL,
    request_context_digest TEXT NOT NULL,
    resolution_request_digest TEXT NOT NULL,
    artifact_digest TEXT NOT NULL,
    owner_principal TEXT NOT NULL,
    classification TEXT NOT NULL,
    artifact_schema JSONB NOT NULL CHECK (jsonb_typeof(artifact_schema) = 'object'),
    artifact_schema_digest TEXT NOT NULL,
    metadata JSONB NOT NULL,
    metadata_digest TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    source_digest TEXT NOT NULL,
    derived_digest TEXT NOT NULL,
    complete_digest TEXT NOT NULL,
    storage_reference TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (task_id, command_id),
    UNIQUE (task_id, command_id, resolution_request_digest),
    FOREIGN KEY (task_id, command_id) REFERENCES agent_commands(task_id, id),
    FOREIGN KEY (connector_id, configuration_version, context_role_id, evidence_type)
        REFERENCES context_definitions(
            connector_id, configuration_version, role_id, evidence_type
        )
);

CREATE TABLE context_plugin_waits (
    id UUID PRIMARY KEY,
    task_id UUID NOT NULL REFERENCES user_tasks(id),
    command_id UUID NOT NULL,
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL CHECK (configuration_version > 0),
    context_role_id TEXT NOT NULL,
    evidence_type TEXT NOT NULL,
    resolution_request_digest TEXT NOT NULL,
    attempt BIGINT NOT NULL CHECK (attempt BETWEEN 1 AND 3),
    retry_after_seconds INTEGER NOT NULL CHECK (retry_after_seconds BETWEEN 1 AND 300),
    state TEXT NOT NULL CHECK (state = 'waiting_for_plugin'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (task_id, command_id, attempt),
    UNIQUE (task_id, command_id, resolution_request_digest, attempt),
    FOREIGN KEY (task_id, command_id) REFERENCES agent_commands(task_id, id),
    FOREIGN KEY (connector_id, configuration_version, context_role_id, evidence_type)
        REFERENCES context_definitions(
            connector_id, configuration_version, role_id, evidence_type
        )
);

CREATE FUNCTION reject_context_artifact_mutation() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'context artifact records are immutable' USING ERRCODE = '55000';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER context_artifacts_reject_update_delete
    BEFORE UPDATE OR DELETE ON context_artifacts
    FOR EACH ROW EXECUTE FUNCTION reject_context_artifact_mutation();

CREATE TRIGGER context_plugin_waits_reject_update_delete
    BEFORE UPDATE OR DELETE ON context_plugin_waits
    FOR EACH ROW EXECUTE FUNCTION reject_context_artifact_mutation();
