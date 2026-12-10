-- Removes the `services` lever from every stored Task access:
-- `moatless_access::Levers::from_stored` refuses a path that names no lever.
-- A lever left out reads as unmentioned, which grants no more than the value
-- removed.
SET LOCAL lock_timeout = '5s';
UPDATE tasks
   SET access = jsonb_set(access, '{levers}', (access->'levers') - 'services')
 WHERE access->'levers' ? 'services';
