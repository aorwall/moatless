-- The format `moatless_types::task::is_valid_task_id` admits, for a writer that
-- skips the creation service. `NOT VALID`: existing rows are not scanned.
SET LOCAL lock_timeout = '5s';

ALTER TABLE tasks ADD CONSTRAINT tasks_task_id_format CHECK (
    task_id ~ '^[a-z0-9]+(-[a-z0-9]+)*$' AND length(task_id) <= 63
) NOT VALID;
