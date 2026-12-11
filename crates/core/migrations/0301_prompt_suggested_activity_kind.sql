-- Adds `prompt_suggested`, the agent's predicted next message after a Turn.
-- `NOT VALID` so the swap takes no scan; 0302 validates it.
SET LOCAL lock_timeout = '5s';

ALTER TABLE conversation_activities DROP CONSTRAINT conversation_activities_kind_check;
ALTER TABLE conversation_activities ADD CONSTRAINT conversation_activities_kind_check CHECK (
    kind = ANY (ARRAY[
        'tool_call', 'thinking', 'user_input_requested', 'plan_updated',
        'user_input_resolved', 'sandbox_status', 'sandbox_warning', 'sandbox_error',
        'context_window_updated', 'agent_switched', 'compaction', 'artifact_shown',
        'secret_requested', 'secret_request_answered',
        'approval_requested', 'approval_resolved',
        'task_requested', 'task_request_answered', 'answer_held', 'answer_released',
        'prompt_suggested'
    ])
) NOT VALID;
