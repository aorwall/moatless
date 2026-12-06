-- Rewrites the rows written before `pull_request` replaced `github_pr`: the
-- adapter name becomes `pull_request` and a legacy `owner/repo#N` subject key
-- `github:github.com/owner/repo#N`. External event ids keep their embedded
-- `owner/repo#N`. Where a legacy row and a current one collapse onto one
-- unique key, the current one, else the oldest, is kept, rather than the
-- rename failing. Only rows written before the switch match.
SET LOCAL lock_timeout = '5s';

CREATE FUNCTION pg_temp.pull_request_key(kind text, key text) RETURNS text
    LANGUAGE sql IMMUTABLE
    AS $$
        SELECT CASE
            WHEN kind IN ('github_pr', 'pull_request') AND key ~ '^[^/#:]+/[^/#:]+#[0-9]{1,18}$'
                THEN 'github:github.com/' || key
            ELSE key
        END
    $$;

CREATE FUNCTION pg_temp.adapter(name text) RETURNS text
    LANGUAGE sql IMMUTABLE
    AS $$ SELECT CASE name WHEN 'github_pr' THEN 'pull_request' ELSE name END $$;

-- task_bindings: unique on (task_id, adapter_kind, subject_kind, subject_key).
-- A dropped duplicate's buffered events go with it (ON DELETE CASCADE).
DELETE FROM task_bindings
WHERE id IN (
    SELECT id FROM (
        SELECT id,
               adapter_kind = 'github_pr' OR subject_kind = 'github_pr' AS legacy,
               row_number() OVER (
                   PARTITION BY task_id,
                                pg_temp.adapter(adapter_kind),
                                pg_temp.adapter(subject_kind),
                                pg_temp.pull_request_key(subject_kind, subject_key)
                   ORDER BY adapter_kind = 'github_pr' OR subject_kind = 'github_pr', created_at
               ) AS rank
        FROM task_bindings
        WHERE adapter_kind = 'github_pr' OR subject_kind IN ('github_pr', 'pull_request')
    ) ranked
    WHERE legacy AND rank > 1
);

UPDATE task_bindings
SET adapter_kind = pg_temp.adapter(adapter_kind),
    subject_kind = pg_temp.adapter(subject_kind),
    subject_key = pg_temp.pull_request_key(subject_kind, subject_key)
WHERE adapter_kind = 'github_pr' OR subject_kind = 'github_pr';

-- adapter_task_creation_claims: primary key (loop_id, subject_kind, subject_key).
DELETE FROM adapter_task_creation_claims
WHERE (loop_id, subject_kind, subject_key) IN (
    SELECT loop_id, subject_kind, subject_key FROM (
        SELECT loop_id, subject_kind, subject_key,
               adapter_kind = 'github_pr' OR subject_kind = 'github_pr' AS legacy,
               row_number() OVER (
                   PARTITION BY loop_id,
                                pg_temp.adapter(subject_kind),
                                pg_temp.pull_request_key(subject_kind, subject_key)
                   ORDER BY adapter_kind = 'github_pr' OR subject_kind = 'github_pr', claimed_at
               ) AS rank
        FROM adapter_task_creation_claims
        WHERE adapter_kind = 'github_pr' OR subject_kind IN ('github_pr', 'pull_request')
    ) ranked
    WHERE legacy AND rank > 1
);

UPDATE adapter_task_creation_claims
SET adapter_kind = pg_temp.adapter(adapter_kind),
    subject_kind = pg_temp.adapter(subject_kind),
    subject_key = pg_temp.pull_request_key(subject_kind, subject_key)
WHERE adapter_kind = 'github_pr' OR subject_kind = 'github_pr';

-- adapter_event_receipts: primary key (adapter_kind, external_event_id, task_id).
DELETE FROM adapter_event_receipts legacy
USING adapter_event_receipts current
WHERE legacy.adapter_kind = 'github_pr'
  AND current.adapter_kind = 'pull_request'
  AND current.external_event_id = legacy.external_event_id
  AND current.task_id = legacy.task_id;

UPDATE adapter_event_receipts
SET adapter_kind = pg_temp.adapter(adapter_kind),
    subject_kind = pg_temp.adapter(subject_kind),
    subject_key = pg_temp.pull_request_key(subject_kind, subject_key)
WHERE adapter_kind = 'github_pr' OR subject_kind = 'github_pr';

UPDATE subscriptions SET adapter_kind = 'pull_request' WHERE adapter_kind = 'github_pr';

UPDATE inbound_message_buffer SET adapter_label = 'pull_request' WHERE adapter_label = 'github_pr';

UPDATE task_outbound_events SET provider = 'pull_request' WHERE provider = 'github_pr';

-- task_inbox: unique on (task_id, adapter, external_message_id). A message
-- that arrived under both names keeps its legacy copy as it is, rather than
-- losing a row of the conversation.
UPDATE task_inbox
SET external_subject_key = pg_temp.pull_request_key(adapter, external_subject_key)
WHERE adapter IN ('github_pr', 'pull_request')
  AND external_subject_key ~ '^[^/#:]+/[^/#:]+#[0-9]{1,18}$';

UPDATE task_inbox legacy
SET adapter = 'pull_request'
WHERE legacy.adapter = 'github_pr'
  AND NOT EXISTS (
      SELECT 1 FROM task_inbox current
      WHERE current.task_id = legacy.task_id
        AND current.adapter = 'pull_request'
        AND current.external_message_id = legacy.external_message_id
  );

DROP FUNCTION pg_temp.pull_request_key(text, text);
DROP FUNCTION pg_temp.adapter(text);
