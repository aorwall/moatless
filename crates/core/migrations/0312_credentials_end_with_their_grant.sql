-- `previous_tokens_until`: until when tokens one generation behind
-- `token_generation` still verify. NULL on a Sandbox no stop has revoked.
--
-- `api_key_id`: the key a session with `authenticated_via = 'api-key'` was
-- exchanged for. No foreign key: a deleted key leaves the id, which is what
-- ends the session. NULL on an older exchanged session, which ends it too.
SET LOCAL lock_timeout = '5s';

ALTER TABLE sandboxes ADD COLUMN previous_tokens_until timestamp with time zone;
ALTER TABLE auth_sessions ADD COLUMN api_key_id text;
