-- Action requests: a Task's agent asks to run an Action defined in Helm's
-- `actions`, a person approves it and the backend runs it. The three
-- activity kinds their cards write are added `NOT VALID` and validated by
-- 0304, outside this lock.
SET LOCAL lock_timeout = '5s';

CREATE TABLE action_requests (
    request_id uuid PRIMARY KEY,
    requester_task_id text NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    action text NOT NULL,
    inputs jsonb NOT NULL,
    reason text NOT NULL DEFAULT '',
    requested_by text NOT NULL,
    requested_by_loop text,
    preview jsonb,
    -- `action::spec::approval_hash` of `inputs` and `preview`: what the
    -- approver saw, passed to the executor with the run.
    approval_hash text NOT NULL,
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'declined', 'expired', 'running', 'succeeded', 'failed')),
    expires_at timestamp with time zone NOT NULL,
    answered_by text,
    answered_by_login text,
    answered_via text,
    answered_at timestamp with time zone,
    started_at timestamp with time zone,
    finished_at timestamp with time zone,
    invocation_id text,
    result jsonb,
    error text,
    created_at timestamp with time zone NOT NULL DEFAULT now()
);

CREATE INDEX action_requests_requester_idx ON action_requests (requester_task_id);
CREATE INDEX action_requests_open_idx ON action_requests (action, status)
    WHERE status IN ('pending', 'running');

ALTER TABLE conversation_activities DROP CONSTRAINT conversation_activities_kind_check;
ALTER TABLE conversation_activities ADD CONSTRAINT conversation_activities_kind_check CHECK (
    kind = ANY (ARRAY[
        'tool_call', 'thinking', 'user_input_requested', 'plan_updated',
        'user_input_resolved', 'sandbox_status', 'sandbox_warning', 'sandbox_error',
        'context_window_updated', 'agent_switched', 'compaction', 'artifact_shown',
        'secret_requested', 'secret_request_answered',
        'approval_requested', 'approval_resolved',
        'task_requested', 'task_request_answered', 'answer_held', 'answer_released',
        'prompt_suggested',
        'action_requested', 'action_answered', 'action_finished'
    ])
) NOT VALID;
