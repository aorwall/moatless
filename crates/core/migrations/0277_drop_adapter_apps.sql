-- contract-after: #1843
-- Every Adapter App is declared in Helm's `connections`; nothing has read or
-- written these tables since #1843. `adapter_app_audit_events` stays as the
-- record of past registrations.
SET LOCAL lock_timeout = '5s';
DROP TABLE adapter_app_secrets;
DROP TABLE adapter_apps;
