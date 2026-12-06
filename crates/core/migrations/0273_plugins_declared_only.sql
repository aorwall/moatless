-- Every plugin is declared in Helm's `plugins.repositories`, and reconcile
-- owns every row whatever `source` says. Rows stay rather than being deleted:
-- `plugin_activations` cascades from `plugins(id)`. The column is left for a
-- backend still running the old code during the rollout.
SET LOCAL lock_timeout = '5s';
UPDATE plugins SET source = 'deployment' WHERE source <> 'deployment';
ALTER TABLE plugins ALTER COLUMN source SET DEFAULT 'deployment';
