-- The Task whose stored access a Task's access meets, as creation named it.
-- No foreign key: a deleted parent leaves the id, so a recompile refuses
-- rather than compiles without the parent's term. NULL on rows from before
-- this column, which read their parent from `task_relations`.
SET LOCAL lock_timeout = '5s';

ALTER TABLE tasks ADD COLUMN access_parent_task_id text;
