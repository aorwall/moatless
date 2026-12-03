-- no-transaction
-- Deleting a trajectory_events row checks every foreign key onto it; each
-- unindexed referencing column (0261-0268) made that a sequential scan per row.
CREATE INDEX CONCURRENTLY trajectory_events_parent_event_id_idx ON trajectory_events (parent_event_id) WHERE parent_event_id IS NOT NULL;
