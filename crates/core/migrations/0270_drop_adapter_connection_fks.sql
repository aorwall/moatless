-- Connections are declared in Helm and held in memory, so no row in
-- adapter_connections backs a connection id any more.
SET LOCAL lock_timeout = '5s';
ALTER TABLE adapter_connection_events DROP CONSTRAINT IF EXISTS adapter_connection_events_connection_id_fkey;
ALTER TABLE subscriptions DROP CONSTRAINT IF EXISTS subscriptions_connection_id_fkey;
ALTER TABLE task_bindings DROP CONSTRAINT IF EXISTS task_bindings_connection_id_fkey;
