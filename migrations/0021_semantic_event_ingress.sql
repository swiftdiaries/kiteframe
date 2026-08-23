CREATE TABLE semantic_event_binding_cursors (
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL,
    binding_id TEXT NOT NULL,
    last_cursor BIGINT NOT NULL DEFAULT 0 CHECK (last_cursor >= 0),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (connector_id, configuration_version, binding_id),
    FOREIGN KEY (connector_id, configuration_version, binding_id)
        REFERENCES connector_event_bindings(connector_id, configuration_version, binding_id)
);

CREATE TABLE semantic_event_deliveries (
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL,
    binding_id TEXT NOT NULL,
    provider_delivery_id TEXT NOT NULL
        CHECK (btrim(provider_delivery_id) <> '')
        CHECK (octet_length(provider_delivery_id) <= 512),
    request_digest TEXT NOT NULL CHECK (length(request_digest) = 64),
    event_type TEXT NOT NULL CHECK (octet_length(event_type) <= 128),
    event_digest TEXT NOT NULL CHECK (length(event_digest) = 64),
    outcome TEXT NOT NULL CHECK (outcome IN ('accepted', 'rejected')),
    event_cursor BIGINT CHECK (event_cursor > 0),
    normalized_event JSONB,
    rejection_code TEXT,
    rejection_metadata JSONB,
    rejection_metadata_bytes BIGINT NOT NULL DEFAULT 0
        CHECK (rejection_metadata_bytes >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (connector_id, configuration_version, binding_id, provider_delivery_id),
    FOREIGN KEY (connector_id, configuration_version, binding_id)
        REFERENCES connector_event_bindings(connector_id, configuration_version, binding_id),
    CHECK (
        (outcome = 'accepted'
            AND event_cursor IS NOT NULL
            AND normalized_event IS NOT NULL
            AND rejection_code IS NULL
            AND rejection_metadata IS NULL
            AND rejection_metadata_bytes = 0)
        OR
        (outcome = 'rejected'
            AND event_cursor IS NULL
            AND normalized_event IS NULL
            AND rejection_code = 'event_invalid'
            AND (rejection_metadata IS NULL OR jsonb_typeof(rejection_metadata) = 'object')
            AND (rejection_metadata IS NOT NULL OR rejection_metadata_bytes = 0))
    )
);

CREATE UNIQUE INDEX semantic_event_deliveries_binding_cursor_unique
    ON semantic_event_deliveries(connector_id, configuration_version, binding_id, event_cursor)
    WHERE event_cursor IS NOT NULL;

CREATE FUNCTION reject_semantic_event_delivery_mutation() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'semantic event deliveries are immutable' USING ERRCODE = '55000';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER semantic_event_deliveries_reject_update_delete
    BEFORE UPDATE OR DELETE ON semantic_event_deliveries
    FOR EACH ROW EXECUTE FUNCTION reject_semantic_event_delivery_mutation();
