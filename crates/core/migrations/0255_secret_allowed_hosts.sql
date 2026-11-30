-- A network secret: the hosts the zone gateway may send this secret's value to.
-- An empty array is a plain secret.
ALTER TABLE secrets ADD COLUMN allowed_hosts text[] NOT NULL DEFAULT '{}';

ALTER TABLE secrets ADD CONSTRAINT secrets_allowed_hosts_kind_chk
    CHECK (cardinality(allowed_hosts) = 0 OR kind IN ('env', 'runtime_file')) NOT VALID;
