-- no-transaction
CREATE INDEX CONCURRENTLY trajectory_sessions_forked_from_event_id_idx ON trajectory_sessions (forked_from_event_id) WHERE forked_from_event_id IS NOT NULL;
