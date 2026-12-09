-- Rewrites a stored `secrets` word as the scopes it granted: `network` was the
-- widest level, so `any`, and `none` is `[]`. `moatless_access::Levers::from_stored`
-- reads only `any` or a scope list, and the release before this one reads both.
SET LOCAL lock_timeout = '5s';
UPDATE tasks
   SET access = jsonb_set(
         access, '{levers,secrets}',
         CASE access->'levers'->>'secrets' WHEN 'network' THEN '"any"'::jsonb ELSE '[]'::jsonb END)
 WHERE jsonb_typeof(access->'levers'->'secrets') = 'string'
   AND access->'levers'->>'secrets' IN ('network', 'none');
