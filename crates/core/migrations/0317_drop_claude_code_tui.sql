-- Moves what ran the removed `claude-code-tui` profile to `claude-code`, which
-- resumes the same transcript files. Event and turn history keeps the old id:
-- `AgentProfile` reads it as `claude-code`.
SET LOCAL lock_timeout = '5s';

UPDATE loop_configs SET agent_profile = 'claude-code' WHERE agent_profile = 'claude-code-tui';
UPDATE tasks SET agent_profile = 'claude-code' WHERE agent_profile = 'claude-code-tui';
UPDATE sandboxes SET agent_profile = 'claude-code' WHERE agent_profile = 'claude-code-tui';
UPDATE sandboxes SET use_tmux = false WHERE use_tmux;
