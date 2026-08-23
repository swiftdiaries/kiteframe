CREATE TABLE connector_configurations (
    connector_id TEXT PRIMARY KEY,
    owner_principal TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE connector_configuration_versions (
    connector_id TEXT NOT NULL REFERENCES connector_configurations(connector_id),
    version BIGINT NOT NULL CHECK (version > 0),
    schema_version BIGINT NOT NULL CHECK (schema_version = 1),
    idempotency_key TEXT NOT NULL CHECK (btrim(idempotency_key) <> ''),
    request_digest TEXT NOT NULL,
    configuration_digest TEXT NOT NULL,
    limits JSONB NOT NULL CHECK (jsonb_typeof(limits) = 'object'),
    configuration JSONB NOT NULL CHECK (jsonb_typeof(configuration) = 'object'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (connector_id, version),
    UNIQUE (connector_id, idempotency_key)
);

CREATE TABLE connector_role_versions (
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL,
    role_id TEXT NOT NULL,
    role_kind TEXT NOT NULL CHECK (role_kind IN ('channel', 'context')),
    role_digest TEXT NOT NULL,
    definition JSONB NOT NULL CHECK (jsonb_typeof(definition) = 'object'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (connector_id, configuration_version, role_id),
    FOREIGN KEY (connector_id, configuration_version)
        REFERENCES connector_configuration_versions(connector_id, version)
);

CREATE TABLE channel_event_definitions (
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL,
    role_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    data_schema JSONB NOT NULL CHECK (jsonb_typeof(data_schema) = 'object'),
    schema_digest TEXT NOT NULL,
    max_normalized_bytes BIGINT NOT NULL CHECK (max_normalized_bytes > 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (connector_id, configuration_version, role_id, event_type),
    FOREIGN KEY (connector_id, configuration_version, role_id)
        REFERENCES connector_role_versions(connector_id, configuration_version, role_id)
);

CREATE TABLE context_definitions (
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL,
    role_id TEXT NOT NULL,
    evidence_type TEXT NOT NULL,
    subject_schema JSONB NOT NULL CHECK (jsonb_typeof(subject_schema) = 'object'),
    artifact_schema JSONB NOT NULL CHECK (jsonb_typeof(artifact_schema) = 'object'),
    definition_digest TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (connector_id, configuration_version, role_id, evidence_type),
    FOREIGN KEY (connector_id, configuration_version, role_id)
        REFERENCES connector_role_versions(connector_id, configuration_version, role_id)
);

CREATE TABLE connector_event_bindings (
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL,
    binding_id TEXT NOT NULL,
    channel_role_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    correlation_paths JSONB NOT NULL CHECK (jsonb_typeof(correlation_paths) = 'array'),
    task_start TEXT NOT NULL CHECK (task_start = 'disabled'),
    binding_digest TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (connector_id, configuration_version, binding_id),
    FOREIGN KEY (connector_id, configuration_version, channel_role_id, event_type)
        REFERENCES channel_event_definitions(connector_id, configuration_version, role_id, event_type)
);

CREATE FUNCTION reject_connector_configuration_mutation() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'connector configuration records are immutable' USING ERRCODE = '55000';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER connector_configurations_reject_update_delete
    BEFORE UPDATE OR DELETE ON connector_configurations
    FOR EACH ROW EXECUTE FUNCTION reject_connector_configuration_mutation();

CREATE TRIGGER connector_configuration_versions_reject_update_delete
    BEFORE UPDATE OR DELETE ON connector_configuration_versions
    FOR EACH ROW EXECUTE FUNCTION reject_connector_configuration_mutation();

CREATE TRIGGER connector_role_versions_reject_update_delete
    BEFORE UPDATE OR DELETE ON connector_role_versions
    FOR EACH ROW EXECUTE FUNCTION reject_connector_configuration_mutation();

CREATE TRIGGER channel_event_definitions_reject_update_delete
    BEFORE UPDATE OR DELETE ON channel_event_definitions
    FOR EACH ROW EXECUTE FUNCTION reject_connector_configuration_mutation();

CREATE TRIGGER context_definitions_reject_update_delete
    BEFORE UPDATE OR DELETE ON context_definitions
    FOR EACH ROW EXECUTE FUNCTION reject_connector_configuration_mutation();

CREATE TRIGGER connector_event_bindings_reject_update_delete
    BEFORE UPDATE OR DELETE ON connector_event_bindings
    FOR EACH ROW EXECUTE FUNCTION reject_connector_configuration_mutation();
