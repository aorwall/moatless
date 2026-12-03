-- no-transaction
CREATE INDEX CONCURRENTLY trajectory_sessions_last_event_id_idx ON trajectory_sessions (last_event_id) WHERE last_event_id IS NOT NULL;
