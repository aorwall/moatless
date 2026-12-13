-- In `public` rather than the current schema, so an isolated E2E schema's
-- migrations find the one copy a database can hold.
CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public;
