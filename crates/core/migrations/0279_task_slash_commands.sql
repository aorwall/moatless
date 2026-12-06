-- The commands a Task's agent session offers under `/`, as its harness last
-- reported them at process start (`agent.slash_commands`). T3's composer lists
-- them, and a Workspace's other Tasks borrow the newest before their own first
-- session.
CREATE TABLE task_slash_commands (
    task_id text NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    harness text NOT NULL,
    commands jsonb NOT NULL,
    reported_at timestamp with time zone NOT NULL DEFAULT now(),
    PRIMARY KEY (task_id, harness)
);
