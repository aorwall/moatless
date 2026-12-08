-- Validates the checks 0284 added `NOT VALID`, under a lock that lets reads
-- and writes go on.
SET LOCAL lock_timeout = '5s';

ALTER TABLE secrets VALIDATE CONSTRAINT secrets_owner_scope_chk;
ALTER TABLE secrets VALIDATE CONSTRAINT secrets_task_lifetime_chk;
ALTER TABLE secrets VALIDATE CONSTRAINT secrets_task_inline_chk;
