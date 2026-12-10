-- The two activity kinds an approval-gated tool call writes
-- (`ActivityKind::ApprovalRequested`, `ApprovalResolved`). Added `NOT VALID`
-- and validated by 0292, outside this lock.
SET LOCAL lock_timeout = '5s';

ALTER TABLE conversation_activities DROP CONSTRAINT conversation_activities_kind_check;
ALTER TABLE conversation_activities ADD CONSTRAINT conversation_activities_kind_check CHECK (
    kind = ANY (ARRAY[
        'tool_call', 'thinking', 'user_input_requested', 'plan_updated',
        'user_input_resolved', 'sandbox_status', 'sandbox_warning', 'sandbox_error',
        'context_window_updated', 'agent_switched', 'compaction', 'artifact_shown',
        'secret_requested', 'secret_request_answered',
        'approval_requested', 'approval_resolved'
    ])
) NOT VALID;
