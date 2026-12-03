-- A network secret's methods and path prefixes, beside its hosts. Empty is any.
-- Fail rather than queue every `secrets` read behind the `ACCESS EXCLUSIVE`
-- lock while an open transaction holds the table.
SET LOCAL lock_timeout = '5s';
ALTER TABLE secrets ADD COLUMN allowed_methods text[] NOT NULL DEFAULT '{}';
ALTER TABLE secrets ADD COLUMN allowed_paths text[] NOT NULL DEFAULT '{}';

-- `NOT VALID` rather than a scan under the `ADD`'s lock: every existing row
-- holds the empty defaults just added, and new rows are still checked.
ALTER TABLE secrets ADD CONSTRAINT secrets_allowed_methods_paths_hosts_chk
    CHECK (
        cardinality(allowed_hosts) > 0
        OR (cardinality(allowed_methods) = 0 AND cardinality(allowed_paths) = 0)
    ) NOT VALID;
