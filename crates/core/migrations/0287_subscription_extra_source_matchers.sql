-- Further sources a Subscription matches besides `source_matcher`; only a
-- Slack Loop listening to several channels sets any. No index: the table holds
-- one row per Loop, and an `= ANY` under `OR` would not use one.
SET LOCAL lock_timeout = '5s';

ALTER TABLE subscriptions
    ADD COLUMN extra_source_matchers text[] NOT NULL DEFAULT '{}';
