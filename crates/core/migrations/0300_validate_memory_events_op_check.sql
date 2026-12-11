-- Validates the check 0299 added `NOT VALID`, under a lock that lets reads and
-- writes go on.
SET LOCAL lock_timeout = '5s';

ALTER TABLE memory_events VALIDATE CONSTRAINT memory_events_op_check;
