-- Who asked a turn to stop, and the sizes of the images a reply embeds.
SET LOCAL lock_timeout = '5s';

-- The first Task whose `moat tasks cancel` or `stop` asked the turn to stop,
-- even if a person's later stop ended it; NULL when no Task asked. No foreign
-- key: the turn outlives that Task.
ALTER TABLE task_turns ADD COLUMN stopped_by_task_id text;

-- `{"<markdown destination>": {"width": n, "height": n}}`, as the Sandbox
-- measured them when it recorded the reply.
ALTER TABLE conversation_messages ADD COLUMN image_sizes jsonb;
