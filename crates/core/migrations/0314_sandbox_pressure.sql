-- One row per Sandbox whose pod last reported memory or its workspace volume
-- near the limit; a calm Sandbox has none. A resource's columns are set
-- together, and NULL while that resource is calm.
SET LOCAL lock_timeout = '5s';

CREATE TABLE sandbox_pressure (
    sandbox_id text PRIMARY KEY REFERENCES sandboxes(sandbox_id) ON DELETE CASCADE,
    memory_since timestamp with time zone,
    memory_used_bytes bigint,
    memory_limit_bytes bigint,
    -- The last OOM kill the memory warning is held for.
    oom_killed_at timestamp with time zone,
    disk_since timestamp with time zone,
    disk_used_bytes bigint,
    disk_limit_bytes bigint,
    -- A pod under pressure reports again well inside the reader's window, so
    -- an older row belongs to a pod that is gone.
    reported_at timestamp with time zone NOT NULL DEFAULT now()
);
