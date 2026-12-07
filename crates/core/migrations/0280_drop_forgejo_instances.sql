-- contract-after: #1844
-- Helm's `connections` declares every Forgejo instance; nothing has read or
-- written this table since #1844.
SET LOCAL lock_timeout = '5s';
DROP TABLE forgejo_instances;
