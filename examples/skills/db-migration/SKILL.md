---
name: db-migration
description: Write a schema migration that is safe to deploy and to roll back.
---

# Database migrations

Use when a change alters a table, column, index, or backfill in a deployed database.

## Before writing

- Read the migration tool the repository uses (Alembic, Diesel, sqlx, Prisma, Flyway, raw SQL) and
  match its file naming, transaction behaviour, and down-migration convention. Do not add a second
  mechanism.
- Find out how large and how hot the affected tables are. A rewrite that locks a large table for
  seconds is an outage, not a migration.
- Check the supported database versions: generated columns, `IF NOT EXISTS`, concurrent index
  builds, and transactional DDL differ between them.

## Rules for a zero-downtime change

1. **Expand, migrate, contract.** Add the new column or table in one deploy, backfill and dual-write
   in the next, remove the old path only after the new one has run in production.
2. Never rename or drop a column in the same release that stops writing it. Old code keeps reading
   during a rolling deploy.
3. New columns that old code cannot fill must be nullable or have a default. Adding `NOT NULL`
   without a default fails on a non-empty table.
4. Build indexes concurrently where the engine supports it, and never inside a transaction that also
   takes an exclusive lock.
5. Backfill in batches keyed by primary key with a bounded `LIMIT`; commit between batches so locks
   stay short and the job is resumable. Record progress so a restart does not start over.
6. Enforce constraints last: add a `NOT VALID` check, backfill, then validate. Add foreign keys only
   after the data satisfies them.

## Down migration

Write the down migration at the same time as the up migration and test it on a copy with production
data. If a rollback cannot restore data the down migration drops, say so in the migration file and
in the pull request instead of pretending it is reversible.

## Verify

- Run up, down, up against a scratch database seeded with realistic rows, including one row that
  violates the new constraint.
- Time the migration on production-sized data, not on three fixture rows. Report the measured
  duration and the locks taken.
- Confirm old code still starts and serves reads against the migrated schema.
