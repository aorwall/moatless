-- When the viewer last moved a Task within the active block: T3's
-- `activeOrderAt`. A client ignores an `active_order_key` without it, so a
-- key stored before this column keeps sorting by return until moved again.
SET LOCAL lock_timeout = '5s';
ALTER TABLE task_follows ADD COLUMN active_order_at timestamptz;
