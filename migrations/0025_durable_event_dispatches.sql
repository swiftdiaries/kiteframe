ALTER TABLE semantic_event_deliveries
    ADD CONSTRAINT semantic_event_deliveries_delivery_cursor_unique
    UNIQUE (
        connector_id,
        configuration_version,
        binding_id,
        provider_delivery_id,
        event_cursor
    );

CREATE TABLE semantic_event_dispatches (
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL CHECK (configuration_version > 0),
    binding_id TEXT NOT NULL,
    provider_delivery_id TEXT NOT NULL,
    event_cursor BIGINT NOT NULL CHECK (event_cursor > 0),
    state TEXT NOT NULL DEFAULT 'unreserved'
        CHECK (state IN ('unreserved', 'reserved', 'unmatched')),
    matched_wait_id UUID REFERENCES durable_event_waits(id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    reserved_at TIMESTAMPTZ,
    unmatched_at TIMESTAMPTZ,
    PRIMARY KEY (
        connector_id,
        configuration_version,
        binding_id,
        provider_delivery_id
    ),
    UNIQUE (matched_wait_id),
    FOREIGN KEY (connector_id, configuration_version, binding_id)
        REFERENCES connector_event_bindings(connector_id, configuration_version, binding_id),
    FOREIGN KEY (
        connector_id,
        configuration_version,
        binding_id,
        provider_delivery_id,
        event_cursor
    ) REFERENCES semantic_event_deliveries(
        connector_id,
        configuration_version,
        binding_id,
        provider_delivery_id,
        event_cursor
    ),
    CHECK (
        (state = 'unreserved'
            AND matched_wait_id IS NULL
            AND reserved_at IS NULL
            AND unmatched_at IS NULL)
        OR
        (state = 'reserved'
            AND matched_wait_id IS NOT NULL
            AND reserved_at IS NOT NULL
            AND unmatched_at IS NULL)
        OR
        (state = 'unmatched'
            AND matched_wait_id IS NULL
            AND reserved_at IS NULL
            AND unmatched_at IS NOT NULL)
    )
);

CREATE INDEX semantic_event_dispatches_unreserved_recovery
    ON semantic_event_dispatches (created_at, connector_id, configuration_version, binding_id,
                                  provider_delivery_id)
    WHERE state = 'unreserved';

CREATE FUNCTION validate_semantic_event_dispatch_wait_binding() RETURNS trigger AS $$
BEGIN
    IF NEW.matched_wait_id IS NOT NULL AND NOT EXISTS (
        SELECT 1
          FROM durable_event_waits AS waits
         WHERE waits.id = NEW.matched_wait_id
           AND waits.connector_id = NEW.connector_id
           AND waits.configuration_version = NEW.configuration_version
           AND waits.binding_id = NEW.binding_id
    ) THEN
        RAISE EXCEPTION 'semantic event dispatch wait binding does not match delivery binding'
            USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER semantic_event_dispatches_validate_wait_binding
    BEFORE INSERT OR UPDATE ON semantic_event_dispatches
    FOR EACH ROW EXECUTE FUNCTION validate_semantic_event_dispatch_wait_binding();

CREATE FUNCTION enforce_semantic_event_dispatch_transition() RETURNS trigger AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.state <> 'unreserved' THEN
            RAISE EXCEPTION 'semantic event dispatches start unreserved' USING ERRCODE = '55000';
        END IF;
        RETURN NEW;
    END IF;

    IF OLD.connector_id IS DISTINCT FROM NEW.connector_id
       OR OLD.configuration_version IS DISTINCT FROM NEW.configuration_version
       OR OLD.binding_id IS DISTINCT FROM NEW.binding_id
       OR OLD.provider_delivery_id IS DISTINCT FROM NEW.provider_delivery_id
       OR OLD.event_cursor IS DISTINCT FROM NEW.event_cursor THEN
        RAISE EXCEPTION 'semantic event dispatch identity is immutable' USING ERRCODE = '55000';
    END IF;
    IF OLD.state <> 'unreserved' OR NEW.state NOT IN ('reserved', 'unmatched') THEN
        RAISE EXCEPTION 'semantic event dispatch transition is not legal' USING ERRCODE = '55000';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER semantic_event_dispatches_enforce_one_way_state
    BEFORE INSERT OR UPDATE ON semantic_event_dispatches
    FOR EACH ROW EXECUTE FUNCTION enforce_semantic_event_dispatch_transition();

CREATE FUNCTION reject_semantic_event_dispatch_delete() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'semantic event dispatches are immutable recovery sources'
        USING ERRCODE = '55000';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER semantic_event_dispatches_reject_delete
    BEFORE DELETE ON semantic_event_dispatches
    FOR EACH ROW EXECUTE FUNCTION reject_semantic_event_dispatch_delete();
