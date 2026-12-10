-- Validates the check 0296 added `NOT VALID`, under a lock that lets reads and
-- writes go on.
SET LOCAL lock_timeout = '5s';

ALTER TABLE conversation_activities VALIDATE CONSTRAINT conversation_activities_kind_check;
