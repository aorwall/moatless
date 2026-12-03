-- no-transaction
CREATE INDEX CONCURRENTLY conversation_usage_trajectory_event_id_idx ON conversation_usage (trajectory_event_id) WHERE trajectory_event_id IS NOT NULL;
