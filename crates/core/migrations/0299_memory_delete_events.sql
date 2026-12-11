-- An admin's delete leaves a `delete` event naming who removed the entry, so
-- the event must outlive its entry: the cascade goes, and the memory sweep
-- deletes events whose entry is gone (`MemoryDao::sweep`). The previous
-- release's deletes then leave orphaned events, which that sweep removes.
SET LOCAL lock_timeout = '5s';

ALTER TABLE memory_events DROP CONSTRAINT IF EXISTS memory_events_entry_id_fkey;

-- `NOT VALID`, and validated by 0300 outside this lock.
ALTER TABLE memory_events DROP CONSTRAINT IF EXISTS memory_events_op_check;
ALTER TABLE memory_events ADD CONSTRAINT memory_events_op_check
    CHECK (op = ANY (ARRAY['put', 'append', 'verify', 'claim', 'release', 'delete'])) NOT VALID;
