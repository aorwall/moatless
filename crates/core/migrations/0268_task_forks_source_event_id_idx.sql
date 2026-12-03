-- no-transaction
CREATE INDEX CONCURRENTLY task_forks_source_event_id_idx ON task_forks (source_event_id) WHERE source_event_id IS NOT NULL;
