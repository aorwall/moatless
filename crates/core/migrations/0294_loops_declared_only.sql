-- Loop activation comes from Helm's `loops` at run time, keyed by Git
-- provenance, so a Loop with none can never run, and an override has no writer
-- left. What startup applied on every boot is applied once here. `active` and
-- `run_as_user_id` stay for a backend still running the old code.
SET LOCAL lock_timeout = '5s';
UPDATE loops SET deleted = true, updated_at = now()
WHERE source_repository_id IS NULL AND NOT deleted;
UPDATE loops SET config_source = 'git', deleted = false, updated_at = now()
WHERE source_repository_id IS NOT NULL AND (config_source <> 'git' OR deleted);
