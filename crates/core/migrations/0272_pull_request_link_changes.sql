-- Counts pull request Bindings that gained or lost a Task, which a T3 client's
-- `pullRequests.subscribeLinkedThreadRefreshes` re-reads linked threads on.
CREATE SEQUENCE pull_request_link_changes;
