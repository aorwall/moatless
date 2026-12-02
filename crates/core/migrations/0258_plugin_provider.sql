-- The source control provider a plugin's `git_url` is read through. Every row
-- before this was read as GitHub, so a host registered in `forgejo_instances`
-- is the only one backfilled otherwise; the default keeps an insert from a
-- replica that names no provider reading as GitHub.
ALTER TABLE plugins ADD COLUMN provider text NOT NULL DEFAULT 'github';

UPDATE plugins p
SET provider = 'forgejo'
FROM forgejo_instances f
WHERE lower(substring(p.git_url FROM '^https?://([^/]+)/')) = lower(f.host);

-- `NOT VALID` rather than a scan under the `ADD`'s lock: every existing row
-- holds a value written just above, and new rows are still checked.
ALTER TABLE plugins ADD CONSTRAINT plugins_provider_chk
    CHECK (provider IN ('github', 'gitlab', 'forgejo')) NOT VALID;
