-- Each Task's compiled Task access, written once at creation. NULL until
-- compiled: the startup backfill compiles every open Task, and a Task left
-- NULL keeps today's behaviour, reading its Workspace's profile.
SET LOCAL lock_timeout = '5s';
ALTER TABLE tasks ADD COLUMN access JSONB;
