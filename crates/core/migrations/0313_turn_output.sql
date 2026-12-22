-- A Turn may be asked for a result that fits a JSON Schema. `output` is the
-- value the backend accepted, and `output_submitted_at` marks that it is there,
-- since JSON `null` is a legal result. `output_error` says why the newest
-- submission was refused, until one is accepted.
SET LOCAL lock_timeout = '5s';

ALTER TABLE task_turns
    ADD COLUMN output_schema jsonb,
    ADD COLUMN output jsonb,
    ADD COLUMN output_submitted_at timestamp with time zone,
    ADD COLUMN output_error text;

-- The schema a Loop asks each turn it starts to answer with.
ALTER TABLE loop_configs ADD COLUMN output_schema jsonb;
