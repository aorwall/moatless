-- `tasks.status` and `task_turns.status` hold `TaskStatus` and `TurnStatus`
-- wire values. `NOT VALID`: no deployment's existing rows were checked against
-- the set, and a failed `VALIDATE` would stop the rollout in the init container
-- (docs/deferred-changes.md, "Validate the status checks").
SET LOCAL lock_timeout = '5s';

ALTER TABLE tasks DROP CONSTRAINT IF EXISTS tasks_status_check;
ALTER TABLE tasks ADD CONSTRAINT tasks_status_check
    CHECK (status = ANY (ARRAY['open', 'closed', 'error'])) NOT VALID;

ALTER TABLE task_turns DROP CONSTRAINT IF EXISTS task_turns_status_check;
ALTER TABLE task_turns ADD CONSTRAINT task_turns_status_check
    CHECK (status = ANY (ARRAY['active', 'completed', 'error', 'stopped', 'interrupted'])) NOT VALID;
