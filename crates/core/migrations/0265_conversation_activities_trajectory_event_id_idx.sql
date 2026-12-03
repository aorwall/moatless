-- no-transaction
CREATE INDEX CONCURRENTLY conversation_activities_trajectory_event_id_idx ON conversation_activities (trajectory_event_id) WHERE trajectory_event_id IS NOT NULL;
