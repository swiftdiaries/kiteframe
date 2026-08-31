ALTER TABLE context_command_reservations
    ADD CONSTRAINT context_command_reservations_id_task_command_unique
    UNIQUE (id, task_id, command_id);

ALTER TABLE context_artifacts
    ADD CONSTRAINT context_artifacts_id_task_command_unique
    UNIQUE (id, task_id, command_id);

CREATE TABLE context_result_dispatches (
    id UUID PRIMARY KEY,
    reservation_id UUID NOT NULL,
    artifact_id UUID NOT NULL,
    task_id UUID NOT NULL,
    command_id UUID NOT NULL,
    expected_task_revision BIGINT NOT NULL CHECK (expected_task_revision > 0),
    expected_command_revision BIGINT NOT NULL CHECK (expected_command_revision >= 0),
    state TEXT NOT NULL DEFAULT 'reserved' CHECK (state IN ('reserved', 'completed', 'late')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    completed_at TIMESTAMPTZ,
    late_at TIMESTAMPTZ,
    CONSTRAINT context_result_dispatches_state_timestamps CHECK (
        (state = 'reserved' AND completed_at IS NULL AND late_at IS NULL)
        OR (state = 'completed' AND completed_at IS NOT NULL AND late_at IS NULL)
        OR (state = 'late' AND completed_at IS NULL AND late_at IS NOT NULL)
    ),
    UNIQUE (artifact_id),
    UNIQUE (task_id, command_id),
    FOREIGN KEY (reservation_id, task_id, command_id)
        REFERENCES context_command_reservations(id, task_id, command_id),
    FOREIGN KEY (artifact_id, task_id, command_id)
        REFERENCES context_artifacts(id, task_id, command_id),
    FOREIGN KEY (task_id, command_id) REFERENCES agent_commands(task_id, id)
);

CREATE FUNCTION enforce_context_result_dispatch_insert_reserved() RETURNS trigger AS $$
BEGIN
    IF NEW.state <> 'reserved'
        OR NEW.completed_at IS NOT NULL
        OR NEW.late_at IS NOT NULL
    THEN
        RAISE EXCEPTION 'context result dispatch must be inserted reserved' USING ERRCODE = '55000';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER context_result_dispatches_require_reserved_insert
    BEFORE INSERT ON context_result_dispatches
    FOR EACH ROW EXECUTE FUNCTION enforce_context_result_dispatch_insert_reserved();

CREATE FUNCTION reject_context_result_dispatch_mutation() RETURNS trigger AS $$
BEGIN
    IF NEW.id IS DISTINCT FROM OLD.id
        OR NEW.reservation_id IS DISTINCT FROM OLD.reservation_id
        OR NEW.artifact_id IS DISTINCT FROM OLD.artifact_id
        OR NEW.task_id IS DISTINCT FROM OLD.task_id
        OR NEW.command_id IS DISTINCT FROM OLD.command_id
        OR NEW.expected_task_revision IS DISTINCT FROM OLD.expected_task_revision
        OR NEW.expected_command_revision IS DISTINCT FROM OLD.expected_command_revision
        OR NEW.created_at IS DISTINCT FROM OLD.created_at
    THEN
        RAISE EXCEPTION 'context result dispatch identity is immutable' USING ERRCODE = '55000';
    END IF;
    IF OLD.state <> 'reserved'
        OR NEW.state NOT IN ('completed', 'late')
        OR (NEW.state = 'completed' AND NEW.completed_at IS NULL)
        OR (NEW.state = 'late' AND NEW.late_at IS NULL)
        OR (NEW.state = 'completed' AND NEW.late_at IS NOT NULL)
        OR (NEW.state = 'late' AND NEW.completed_at IS NOT NULL)
    THEN
        RAISE EXCEPTION 'context result dispatch state transition is invalid' USING ERRCODE = '55000';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER context_result_dispatches_reject_identity_mutation
    BEFORE UPDATE OR DELETE ON context_result_dispatches
    FOR EACH ROW EXECUTE FUNCTION reject_context_result_dispatch_mutation();
