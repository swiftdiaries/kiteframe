ALTER TABLE semantic_event_dispatches
    ADD COLUMN reserved_task_revision BIGINT,
    ADD COLUMN reserved_command_revision BIGINT,
    ADD COLUMN stale_reason TEXT,
    ADD COLUMN stale_at TIMESTAMPTZ;

-- 0025's transition trigger rejects any update to an already-reserved row.
-- Replace it before backfilling the immutable fence pair; the narrowly scoped
-- same-state branch below exists only for this NULL-to-value migration.
CREATE OR REPLACE FUNCTION enforce_semantic_event_dispatch_transition() RETURNS trigger AS $$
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
    IF NEW.state IN ('reserved', 'stale') AND NOT EXISTS (
        SELECT 1
          FROM durable_event_waits AS waits
         WHERE waits.id = NEW.matched_wait_id
           AND waits.expected_task_revision = NEW.reserved_task_revision
           AND waits.expected_command_revision = NEW.reserved_command_revision
    ) THEN
        RAISE EXCEPTION 'semantic event dispatch fence does not match durable wait'
            USING ERRCODE = '23514';
    END IF;
    IF OLD.state = 'reserved' AND NEW.state = 'reserved'
       AND OLD.reserved_task_revision IS NULL
       AND OLD.reserved_command_revision IS NULL
       AND NEW.reserved_task_revision IS NOT NULL
       AND NEW.reserved_command_revision IS NOT NULL
       AND OLD.matched_wait_id = NEW.matched_wait_id
       AND OLD.reserved_at = NEW.reserved_at
       AND OLD.unmatched_at = NEW.unmatched_at
       AND NEW.stale_reason IS NULL AND NEW.stale_at IS NULL THEN
        RETURN NEW;
    END IF;
    IF OLD.state = 'unreserved' AND NEW.state IN ('reserved', 'unmatched') THEN
        RETURN NEW;
    END IF;
    IF OLD.state = 'reserved' AND NEW.state = 'stale'
       AND OLD.matched_wait_id IS NOT DISTINCT FROM NEW.matched_wait_id
       AND OLD.reserved_at IS NOT DISTINCT FROM NEW.reserved_at
       AND OLD.unmatched_at IS NOT DISTINCT FROM NEW.unmatched_at
       AND OLD.reserved_task_revision IS NOT DISTINCT FROM NEW.reserved_task_revision
       AND OLD.reserved_command_revision IS NOT DISTINCT FROM NEW.reserved_command_revision THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'semantic event dispatch transition is not legal' USING ERRCODE = '55000';
END;
$$ LANGUAGE plpgsql;

UPDATE semantic_event_dispatches AS dispatches
   SET reserved_task_revision = waits.expected_task_revision,
       reserved_command_revision = waits.expected_command_revision
  FROM durable_event_waits AS waits
 WHERE dispatches.state = 'reserved'
   AND dispatches.reserved_task_revision IS NULL
   AND dispatches.reserved_command_revision IS NULL
   AND dispatches.matched_wait_id = waits.id;

ALTER TABLE semantic_event_dispatches
    DROP CONSTRAINT semantic_event_dispatches_state_check,
    ADD CONSTRAINT semantic_event_dispatches_state_check
        CHECK (state IN ('unreserved', 'reserved', 'unmatched', 'stale')),
    DROP CONSTRAINT semantic_event_dispatches_check,
    ADD CONSTRAINT semantic_event_dispatches_lifecycle_check CHECK (
        (state = 'unreserved'
            AND matched_wait_id IS NULL
            AND reserved_at IS NULL
            AND unmatched_at IS NULL
            AND reserved_task_revision IS NULL
            AND reserved_command_revision IS NULL
            AND stale_reason IS NULL
            AND stale_at IS NULL)
        OR
        (state = 'reserved'
            AND matched_wait_id IS NOT NULL
            AND reserved_at IS NOT NULL
            AND unmatched_at IS NULL
            AND reserved_task_revision IS NOT NULL
            AND reserved_command_revision IS NOT NULL
            AND stale_reason IS NULL
            AND stale_at IS NULL)
        OR
        (state = 'unmatched'
            AND matched_wait_id IS NULL
            AND reserved_at IS NULL
            AND unmatched_at IS NOT NULL
            AND reserved_task_revision IS NULL
            AND reserved_command_revision IS NULL
            AND stale_reason IS NULL
            AND stale_at IS NULL)
        OR
        (state = 'stale'
            AND matched_wait_id IS NOT NULL
            AND reserved_at IS NOT NULL
            AND unmatched_at IS NULL
            AND reserved_task_revision IS NOT NULL
            AND reserved_command_revision IS NOT NULL
            AND stale_reason IS NOT NULL
            AND btrim(stale_reason) <> ''
            AND octet_length(stale_reason) <= 128
            AND stale_at IS NOT NULL)
    );
