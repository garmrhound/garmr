# Migrations

Embedded into the binary with `sqlx::migrate!` and applied at startup. Files are named `<version>_<description>.sql`; sqlx ignores anything else, including this README.

A migration is never edited once committed. Change the schema with a new file.

**Expand only.** During a rolling deploy, old and new replicas share one database, and an old replica may restart after a new one has migrated (Garmr tolerates migrations it doesn't know). So a migration only ever adds: new tables, new nullable or defaulted columns, new indexes. Removing or renaming something takes two releases: first stop using it, then drop it in a later release.
