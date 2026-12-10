-- Task requests: a Task asks for a Task in a Workspace it may not create one
-- in, a person approves it, and each answer the new Task gives waits in
-- `held_answers` until a person releases it. The four activity kinds their
-- cards write are added `NOT VALID` and validated by 0297, outside this lock.
SET LOCAL lock_timeout = '5s';

CREATE TABLE task_requests (
    request_id uuid PRIMARY KEY,
    requester_task_id text NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    workspace text NOT NULL,
    message text NOT NULL,
    reason text NOT NULL DEFAULT '',
    requested_by text NOT NULL,
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'approving', 'approved', 'declined')),
    -- When an approver claimed it; a claim older than five minutes is stale.
    claimed_at timestamp with time zone,
    answered_by text,
    answered_at timestamp with time zone,
    target_task_id text REFERENCES tasks(task_id) ON DELETE SET NULL,
    link_expires_at timestamp with time zone,
    link_ended_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL DEFAULT now()
);

CREATE INDEX task_requests_requester_idx ON task_requests (requester_task_id);
CREATE INDEX task_requests_target_idx ON task_requests (target_task_id)
    WHERE target_task_id IS NOT NULL;

CREATE TABLE held_answers (
    answer_id uuid PRIMARY KEY,
    request_id uuid NOT NULL REFERENCES task_requests(request_id) ON DELETE CASCADE,
    target_task_id text NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    turn_number integer NOT NULL,
    text text NOT NULL,
    status text NOT NULL DEFAULT 'held' CHECK (status IN ('held', 'released', 'withheld')),
    decided_by text,
    decided_at timestamp with time zone,
    created_at timestamp with time zone NOT NULL DEFAULT now(),
    UNIQUE (target_task_id, turn_number)
);

ALTER TABLE conversation_activities DROP CONSTRAINT conversation_activities_kind_check;
ALTER TABLE conversation_activities ADD CONSTRAINT conversation_activities_kind_check CHECK (
    kind = ANY (ARRAY[
        'tool_call', 'thinking', 'user_input_requested', 'plan_updated',
        'user_input_resolved', 'sandbox_status', 'sandbox_warning', 'sandbox_error',
        'context_window_updated', 'agent_switched', 'compaction', 'artifact_shown',
        'secret_requested', 'secret_request_answered',
        'approval_requested', 'approval_resolved',
        'task_requested', 'task_request_answered', 'answer_held', 'answer_released'
    ])
) NOT VALID;
