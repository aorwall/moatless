-- no-transaction
CREATE INDEX CONCURRENTLY task_inbox_text_trgm_idx ON task_inbox USING gin (text public.gin_trgm_ops) WHERE origin <> 'sandbox';
