-- Which Tasks saw an entry's summary in `list`, `search` or a preload index,
-- beside `memory_reads`, which counts only `get`.
CREATE TABLE memory_listings (
    entry_id text NOT NULL REFERENCES memory_entries(entry_id) ON DELETE CASCADE,
    task_id text NOT NULL,
    listed_at timestamp with time zone DEFAULT now() NOT NULL,
    PRIMARY KEY (entry_id, task_id)
);
