-- The size an agent resized its sandbox to, a `ResourceOverride`. It holds for
-- the life of the task: every later pod build applies it. NULL keeps the
-- Workspace's sizing.
ALTER TABLE sandboxes ADD COLUMN resource_override jsonb;
