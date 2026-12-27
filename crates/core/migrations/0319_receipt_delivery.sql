-- When an Adapter event's receipt was claimed, and when its delivery to the
-- Task landed: NULL while an attempt holds the claim. Both default to now(),
-- so a row that exists, or that the previous release writes, is delivered.
SET LOCAL lock_timeout = '5s';

ALTER TABLE adapter_event_receipts
    ADD COLUMN claimed_at timestamptz NOT NULL DEFAULT now(),
    ADD COLUMN delivered_at timestamptz DEFAULT now();
