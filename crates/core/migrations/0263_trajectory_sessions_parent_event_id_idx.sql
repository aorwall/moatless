-- no-transaction
CREATE INDEX CONCURRENTLY trajectory_sessions_parent_event_id_idx ON trajectory_sessions (parent_event_id) WHERE parent_event_id IS NOT NULL;
