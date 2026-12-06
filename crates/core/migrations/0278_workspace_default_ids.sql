-- Workspaces now come from Helm, not rows, so nothing may reference a
-- `workspaces` row by foreign key. Each repository's default Workspace takes
-- the id `ws_repo_<repository id>` it is derived under, in `workspaces` too,
-- so the previous release still finds its rows during the rollout.
--
-- One transaction rather than startup batches: the previous release joins
-- `tasks` to `workspaces`, so a renamed row must move with its Tasks. `tasks`
-- held about 21k rows on the busiest known deployment (2026-12-06). A Task row
-- locked past `lock_timeout` aborts the whole file, and the next start retries.
SET LOCAL lock_timeout = '5s';

ALTER TABLE plugin_activations DROP CONSTRAINT IF EXISTS plugin_activations_workspace_id_fkey;
ALTER TABLE sandboxes DROP CONSTRAINT IF EXISTS sandboxes_workspace_id_fkey;
ALTER TABLE workspace_credentials DROP CONSTRAINT IF EXISTS workspace_credentials_workspace_id_fkey;
ALTER TABLE workspace_repos DROP CONSTRAINT IF EXISTS workspace_repos_workspace_id_fkey;

CREATE TEMP TABLE default_workspace_ids ON COMMIT DROP AS
SELECT id AS old_id, 'ws_repo_' || source_repository_id AS new_id
FROM workspaces
WHERE source = 'git'
  AND source_key = 'default'
  AND source_repository_id IS NOT NULL
  AND id <> 'ws_repo_' || source_repository_id;

UPDATE workspaces w SET id = m.new_id FROM default_workspace_ids m WHERE w.id = m.old_id;
UPDATE workspace_repos t SET workspace_id = m.new_id FROM default_workspace_ids m WHERE t.workspace_id = m.old_id;
UPDATE tasks t SET workspace_id = m.new_id FROM default_workspace_ids m WHERE t.workspace_id = m.old_id;
UPDATE sandboxes t SET workspace_id = m.new_id FROM default_workspace_ids m WHERE t.workspace_id = m.old_id;
UPDATE loop_configs t SET workspace_id = m.new_id FROM default_workspace_ids m WHERE t.workspace_id = m.old_id;
UPDATE workspace_listing_changes t SET workspace_id = m.new_id FROM default_workspace_ids m WHERE t.workspace_id = m.old_id;
UPDATE plugin_activations t SET workspace_id = m.new_id FROM default_workspace_ids m WHERE t.workspace_id = m.old_id;
UPDATE workspace_credentials t SET workspace_id = m.new_id FROM default_workspace_ids m WHERE t.workspace_id = m.old_id;
UPDATE memory_entries t SET scope_id = m.new_id FROM default_workspace_ids m
WHERE t.scope_kind = 'workspace' AND t.scope_id = m.old_id;
UPDATE record_collections t SET scope_id = m.new_id FROM default_workspace_ids m
WHERE t.scope_kind = 'workspace' AND t.scope_id = m.old_id;
