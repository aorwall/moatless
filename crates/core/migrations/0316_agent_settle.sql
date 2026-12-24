-- The turn whose end settles the Task, as its agent asked with
-- `moat tasks settle`. It stays set once settled, beside `auto_settled_at`, and
-- new activity clears both.
SET LOCAL lock_timeout = '5s';

ALTER TABLE tasks ADD COLUMN agent_settle_turn integer;
