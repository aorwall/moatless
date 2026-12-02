-- PEM certificates a Forgejo instance behind a private CA is trusted with, on
-- top of the platform's roots. NULL trusts the platform's roots only.
ALTER TABLE forgejo_instances ADD COLUMN ca_bundle_pem text;
