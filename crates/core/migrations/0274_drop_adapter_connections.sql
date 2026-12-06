-- contract-after: #1832
-- Connections are declared in Helm and held in memory; nothing has read or
-- written this table since #1832, and 0270 dropped the keys that named it.
SET LOCAL lock_timeout = '5s';
DROP TABLE adapter_connections;
