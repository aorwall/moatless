-- The label of each record, which a Sandbox's reads test
-- (`moatless_core::clearance::RecordGate`): `writer_task_id` is the writing
-- Task, NULL for a person; `sealed_profile` is NULL for Trusted, else the
-- profile it is Sealed on.
--
-- `sealed_profile = ''` (`UNRESOLVED_PROFILE`) is a label not resolved yet,
-- which no Sandbox reads. The default gives it to every existing row and to
-- each row a replica predating this inserts; current writers always set the
-- column. `moatless_tasks::record_access` resolves those rows at each start
-- from their Workspace's profile, which lives in config rather than here.
ALTER TABLE memory_entries
    ADD COLUMN writer_task_id text,
    ADD COLUMN sealed_profile text DEFAULT '';
ALTER TABLE collection_records
    ADD COLUMN writer_task_id text,
    ADD COLUMN sealed_profile text DEFAULT '';
ALTER TABLE feedback
    ADD COLUMN writer_task_id text,
    ADD COLUMN sealed_profile text DEFAULT '';
ALTER TABLE task_artifacts
    ADD COLUMN writer_task_id text,
    ADD COLUMN sealed_profile text DEFAULT '';
