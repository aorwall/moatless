-- Removes the `tasks` and `sourceControl.repositories` levers from every
-- stored Task access: `moatless_access::Levers::from_stored` refuses a path
-- that names no lever. A lever left out reads as unmentioned, which grants no
-- more than the value removed; the release before this one reads it so, and
-- its data gate only logs.
SET LOCAL lock_timeout = '5s';
UPDATE tasks
   SET access = jsonb_set(
         access, '{levers}',
         (access->'levers') - 'tasks.read' - 'tasks.write' - 'sourceControl.repositories')
 WHERE access->'levers' ?| ARRAY['tasks.read', 'tasks.write', 'sourceControl.repositories'];
