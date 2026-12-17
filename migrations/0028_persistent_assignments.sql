CREATE TABLE assignment_wakes (
    task_id UUID PRIMARY KEY REFERENCES user_tasks(id),
    every_seconds BIGINT NOT NULL CHECK (every_seconds BETWEEN 60 AND 86400),
    deadline_at TIMESTAMPTZ NOT NULL,
    next_wake_at TIMESTAMPTZ NOT NULL,
    generation BIGINT NOT NULL DEFAULT 0 CHECK (generation >= 0)
);

CREATE TABLE observations (
    id UUID PRIMARY KEY,
    task_id UUID NOT NULL REFERENCES user_tasks(id),
    generation BIGINT NOT NULL CHECK (generation > 0),
    condition TEXT NOT NULL,
    evidence_type TEXT NOT NULL,
    connector_id TEXT NOT NULL,
    configuration_version BIGINT NOT NULL,
    context_role_id TEXT NOT NULL,
    verdict TEXT NOT NULL CHECK (verdict IN ('satisfied', 'unsatisfied')),
    facts JSONB NOT NULL,
    source_digest TEXT NOT NULL,
    observed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    idempotency_key TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    UNIQUE (task_id, generation, condition),
    UNIQUE (task_id, idempotency_key),
    FOREIGN KEY (connector_id, configuration_version, context_role_id, evidence_type)
        REFERENCES context_definitions(connector_id, configuration_version, role_id, evidence_type)
);

CREATE FUNCTION reject_observation_mutation() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'observations are immutable' USING ERRCODE = '55000';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER observations_reject_update_delete
    BEFORE UPDATE OR DELETE ON observations
    FOR EACH ROW EXECUTE FUNCTION reject_observation_mutation();

ALTER TABLE agent_task_events DROP CONSTRAINT agent_task_events_kind_check;
ALTER TABLE agent_task_events
    ADD CONSTRAINT agent_task_events_kind_check CHECK (kind IN (
        'agent.started', 'command.claimed', 'runtime.transition_committed',
        'runtime.command_unavailable', 'goal.completed', 'goal.blocked',
        'task.paused', 'task.resumed', 'task.cancelled', 'task.failed',
        'task.succeeded', 'controller.woke', 'observation.recorded',
        'controller.slept', 'assignment.expired'
    ));
