-- A task secret: a value a person gives one Task, read only through
-- `moat secret run` and deleted after use (`lifetime`), on settle, on close,
-- or with the Task (the FK cascade).
-- The checks are added `NOT VALID` and validated by 0285, outside this lock.
SET LOCAL lock_timeout = '5s';

ALTER TABLE secrets
    ADD COLUMN task_id text REFERENCES tasks(task_id) ON DELETE CASCADE,
    ADD COLUMN lifetime text,
    ADD COLUMN first_used_turn integer,
    ADD COLUMN uses integer NOT NULL DEFAULT 0;

ALTER TABLE secrets DROP CONSTRAINT secrets_owner_scope_chk;
ALTER TABLE secrets ADD CONSTRAINT secrets_owner_scope_chk CHECK (
    (scope = 'user' AND owner_user_id IS NOT NULL AND task_id IS NULL)
    OR (scope = 'global' AND owner_user_id IS NULL AND task_id IS NULL)
    OR (scope = 'task' AND owner_user_id IS NULL AND task_id IS NOT NULL)
) NOT VALID;

ALTER TABLE secrets ADD CONSTRAINT secrets_task_lifetime_chk CHECK (
    (scope = 'task') = (lifetime IS NOT NULL)
    AND (lifetime IS NULL OR lifetime IN ('once', 'turn', 'task'))
) NOT VALID;

-- A task secret is stored inline: `TaskSecrets::take` decrypts the row.
ALTER TABLE secrets ADD CONSTRAINT secrets_task_inline_chk CHECK (
    scope <> 'task' OR value_ciphertext IS NOT NULL
) NOT VALID;

-- The old key index reads a task secret's owner as '', so two Tasks could not
-- hold the same key.
CREATE UNIQUE INDEX secrets_scope_owner_key_uq
    ON secrets (scope, COALESCE(owner_user_id, task_id, ''), key);
DROP INDEX secrets_scope_key_uq;

CREATE INDEX secrets_task_id_idx ON secrets (task_id) WHERE task_id IS NOT NULL;
