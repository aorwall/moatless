-- contract-after: #1967
-- contract-after: #1729
-- contract-after: #2135
-- Nothing reads or writes these. A repository's credential is the user's own or
-- a declared secret, each Member's command count lives in
-- `task_running_commands`, and skill sets are declared in Helm.
SET LOCAL lock_timeout = '5s';
DROP TABLE workspace_credentials;
DROP TABLE plugin_activations;
ALTER TABLE sandboxes DROP COLUMN running_commands;
