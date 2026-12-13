-- no-transaction
CREATE INDEX CONCURRENTLY conversation_messages_text_trgm_idx ON conversation_messages USING gin (text public.gin_trgm_ops) WHERE parent_tool_use_id IS NULL;
