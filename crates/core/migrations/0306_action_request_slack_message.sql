-- The Slack message an Action request was posted as for its approvers
-- (`approvedBy.slack`), so an answer, a run's end or an expiry rewrites it.
-- All three are set together, or none for a request posted nowhere.
SET LOCAL lock_timeout = '5s';

ALTER TABLE action_requests
    ADD COLUMN slack_connection text,
    ADD COLUMN slack_channel text,
    ADD COLUMN slack_ts text;
