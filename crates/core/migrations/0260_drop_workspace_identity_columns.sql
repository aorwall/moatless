-- contract-after: #1778
-- A Workspace's sandbox identity is its identity grant's `profile`, resolved
-- when a pod starts; nothing reads or writes these columns.
ALTER TABLE workspaces DROP COLUMN sandbox_service_account;
ALTER TABLE workspaces DROP COLUMN network_profile;
