-- A Loop's LOOP.md `policy`: the name of a policy under Helm's
-- `accessPolicies.policies`. NULL is a Loop that names none.
ALTER TABLE loop_configs ADD COLUMN policy TEXT;
