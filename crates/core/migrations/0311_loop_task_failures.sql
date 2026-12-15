-- A Loop Task's agent failing since its last completed turn: one row per
-- failing Task, deleted when a turn completes. Every replica exports these
-- rows as the gauges the `LoopTaskFailing` alert reads.
SET LOCAL lock_timeout = '5s';

CREATE TABLE loop_task_failures (
    task_id text PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
    failures integer NOT NULL CHECK (failures > 0),
    last_error text NOT NULL,
    first_failed_at timestamp with time zone NOT NULL,
    last_failed_at timestamp with time zone NOT NULL
);
