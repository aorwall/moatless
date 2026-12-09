-- The viewer's thread group for a Task, on their follow: T3's `ThreadGroup`
-- (`moatless_tasks::task::group`). Threads sharing `group_id` form one group.
-- The check is `NOT VALID` so adding it scans nothing; every existing row is
-- NULL in both and satisfies it.
SET LOCAL lock_timeout = '5s';
ALTER TABLE task_follows
    ADD COLUMN group_id text,
    ADD COLUMN group_name text,
    ADD CONSTRAINT task_follows_group_whole
        CHECK ((group_id IS NULL) = (group_name IS NULL)) NOT VALID;
