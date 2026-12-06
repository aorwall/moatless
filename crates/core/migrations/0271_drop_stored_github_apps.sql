-- Every GitHub App is declared in Helm's connections[provider=github].apps;
-- nothing reads a stored one. Their secrets go with them through the
-- `adapter_app_secrets` ON DELETE CASCADE. `adapter_app_audit_events` keeps the
-- record of who registered, rotated and removed them.
DELETE FROM adapter_apps WHERE adapter_kind = 'github';
