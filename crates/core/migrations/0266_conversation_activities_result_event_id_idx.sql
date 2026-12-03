-- no-transaction
CREATE INDEX CONCURRENTLY conversation_activities_result_event_id_idx ON conversation_activities (result_event_id) WHERE result_event_id IS NOT NULL;
