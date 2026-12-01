-- Each Member's own `moat cmd` count. A Sandbox's total is the sum over its
-- Members, read where it is needed; `sandboxes.running_commands` is no longer
-- written.
CREATE TABLE task_running_commands (
    task_id text PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
    running integer NOT NULL DEFAULT 0,
    updated_at timestamp with time zone NOT NULL DEFAULT now()
);

-- Before this table, a Sandbox's count was only ever written by the Member
-- that owns it, so that Member carries the existing total.
INSERT INTO task_running_commands (task_id, running)
SELECT t.task_id, s.running_commands
FROM sandboxes s
JOIN tasks t ON t.task_id = s.sandbox_id
WHERE s.running_commands > 0;
