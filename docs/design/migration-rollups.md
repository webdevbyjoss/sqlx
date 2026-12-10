# Migration rollups

A rollup replaces a long run of migrations with a few baseline files that build the same database. Once a rollup is run, all new databases start from the baseline dump, existing databases have their history rows swapped for the baseline rows, and the old migration files are moved to `migrations/.old/` and eventually removed.

## Contents

1. [Problem](#problem)
2. [Layout](#layout)
3. [Run time](#run-time)
4. [Rollout](#rollout)
5. [Decisions](#decisions)
6. [Other tools](#other-tools)
7. [Generating a baseline](#generating-a-baseline)
8. [API](#api)
9. [CLI](#cli)
10. [Tests](#tests)
11. [Phases](#phases)
12. [Open questions](#open-questions)

## Problem

- `migrations/` grows without bound.
- A fresh database replays every migration: `ALTER`s of tables that a later migration drops, and data fixes that touch no rows. Test databases created by `#[sqlx::test]` pay this cost on every run.
- sqlx cannot consolidate migrations:
  - `_sqlx_migrations` stores a checksum per applied file ([`migration.rs` L86-L88](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migration.rs#L86-L88));
  - deleting a file fails with `VersionMissing` ([`migrator.rs` L363-L380](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migrator.rs#L363-L380));
  - editing one fails with `VersionMismatch`.
- Today's workarounds:
  - editing `_sqlx_migrations` by hand ([discussion 4456](https://github.com/transact-rs/sqlx/discussions/4456));
  - dropping the table ([discussion 2431](https://github.com/transact-rs/sqlx/discussions/2431));
  - wrapper code around `migrate!()` ([eros-engine#457](https://github.com/etherfunlab/eros-engine/pull/457), [forge#500](https://github.com/forgepkg/forge/pull/500)).

  Each one either skips checking that a database reached the consolidation point or refuses old databases outright.

## Layout

```text
migrations/
├── 1_schema.sql                 baseline part 1: extensions, types, tables, functions
├── 2_seed.sql                   baseline part 2: rows the old migrations inserted
├── 3_constraints.sql            baseline part 3: indexes, constraints, triggers
├── 20261210093000_add_tags.sql  written after the rollup
└── .old/
    ├── BASELINE
    ├── 20250101000000_init.sql  the retired set, unchanged
    ├── …
    └── 20261201120000_last.sql
```

`migrations/.old/BASELINE` is a line format, so reading it needs no TOML support (the `migrate` feature does not include `toml`):

```text
# Written by `sqlx migrate rollup`.
# convert: whether existing databases are converted (see Rollout).
# Then one line per baseline file: version, and the checksum written by a passing `sqlx migrate rollup check`.
# The highest version is the threshold: every new file at or below it must be listed.
convert false
1 8c6f…
2 41d0…
3 e7a2…
```

- **Checksums** are the resolver's checksums under the active configuration, so `ignored-chars` applies ([`source.rs` L276, L296-L303](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/source.rs#L296-L303)). They are the values the conversion inserts.
- **Embedding.** `migrate!()` embeds `.old/*.sql` and `BASELINE` with `include_str!`, so an edit to either triggers a rebuild ([`migrate.rs` L61-L62](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-macros-core/src/migrate.rs#L61-L62)).
- **`#[sqlx::test]`** embeds only the new set. Test databases are always fresh.
- **Older sqlx versions** skip subdirectories ([`source.rs` L206-L209](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/source.rs#L206-L209)), so they see only the new set ([Rollout](#rollout) covers the risk).

## Run time

The planner first classifies the applied rows, counting only rows that belong to the new set or the old set. Rows of other migrators sharing the table are tolerated under `ignore_missing`, as today.

```mermaid
flowchart TD
    A[Static checks, then take the lock] --> B{Any known rows?}
    B -- no --> F[Fresh: run the new set]
    B -- yes --> C{All rows in the new set?}
    C -- yes --> N[Run pending new migrations]
    C -- no --> D{.old present, and all rows in the old set<br/>or in the new set above the threshold?}
    D -- no --> X[Refuse, naming the first row that fits neither]
    D -- yes --> E[Apply missing old migrations]
    E --> G{convert?}
    G -- yes --> H[Convert in one transaction]
    G -- no --> N
    H --> N
```

| Case | Applied rows | Result |
|---|---|---|
| Fresh | none known | Baseline and later files run |
| Current | all in the new set | Pending new files run |
| Old | old-set rows, plus any new files above the threshold | Missing old files run; with `convert`, the history is converted; pending new files above the threshold run |
| Neither | a row in neither set, or a checksum that differs | `VersionMissing` or `VersionMismatch`, naming the version |
| Old, `.old/` deleted | old-set rows | `VersionMissing`; recovery is to run a release that still has `.old/`, then the current one |

The conversion runs in one transaction:

```sql
BEGIN;                                  -- BEGIN IMMEDIATE on SQLite
DELETE FROM _sqlx_migrations WHERE version = ANY($1);   -- old-set versions; batched on MySQL and SQLite
-- the deleted row count must equal the number of old-set rows the planner saw; otherwise ROLLBACK and plan again
INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
VALUES /* one row per BASELINE line, execution_time -1 as skip writes */;
COMMIT;
```

- **Row-count check.** Conversion is safe without a working lock: SQLite's lock is a no-op ([`migrate.rs` L149-L155](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-sqlite/src/migrate.rs#L149-L155)), `set_locking(false)` disables it, and `sqlx migrate run` takes none. A second process whose plan went stale rolls back and plans again, finding the database current.
- **Rows above the threshold stay.** In a mixed history they are kept and never deleted.
- **The deleted rows are logged** (version, description, `installed_on`) before they are removed, because the table no longer holds them afterwards.

## Rollout

Conversion is one-way. After it, a release built before the rollup sees an unknown history. With the default settings it stops with `VersionMissing`. With `set_ignore_missing(true)` ([`migrator.rs` L367-L369](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migrator.rs#L367-L369)), it finds none of its versions recorded and applies the old set again. The same happens to an older sqlx reading the new layout. So conversion is switched on one release after the rollup ships:

| Release | `BASELINE` | Fresh database | Old database | Rolling back to the previous release |
|---|---|---|---|---|
| A | `convert false` | Baseline | Stays on the old history; new files above the threshold apply on top | Safe: old rows are untouched |
| B | `convert true` | Baseline | Converted | Safe: release A recognises converted databases as current |
| C | `.old/` deleted | Baseline | `VersionMissing` | Safe |

## Decisions

### 1. Old history rows are replaced

- **Why not keep them.** sqlx rejects applied rows it doesn't recognise. Keeping the old rows would mean shipping the retired checksums in every build until another command removed them.
- **Version numbers.** Kept rows would also occupy their version numbers, so the new set could never start again at 1.
- **Works on every driver.** The conversion only touches the history table, with plain DML.

### 2. A database is recognised by every row, new set first

- **Matching.** Rows are matched by version and checksum, against the new set first, then the old set.
- **Verbatim copies.** Old files copied unchanged into the new set resolve to the new set. A database holding only those rows runs the remaining baseline files, which lead to the same end state.
- **Mixed histories.** A database on the old set may also have new files above the threshold applied, for example from a branch merged during release A. It is classified as old.
- **Shared tables.** Conversion deletes exactly the old set's versions, so other migrators sharing the table keep their rows ([issue 1189](https://github.com/transact-rs/sqlx/issues/1189)).

### 3. A database behind the cut catches up while `.old/` exists

Missing old migrations run before conversion, each in its own transaction where the driver supports one. MySQL commits DDL implicitly and does not honour `-- no-transaction` ([`migrate.rs` L201](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-mysql/src/migrate.rs#L201)). Applying old SQL by hand writes no history rows, so recovery always runs a release's migrator.

### 4. `BASELINE` lists its files

- **The check.** `migrate!()` and the CLI fail when a new file at or below the threshold is not listed.
- **Why.** A branch started before the rollup and merged after it carries a file that sorts below a timestamped baseline. Without the check, converted databases would record that file as applied without running it.
- **Where it matters.** Baselines numbered from 1 sort below every timestamp and never hit this case.

### 5. Conversion is switched on separately

The `convert` line keeps conversion off in the release that introduces the rollup ([Rollout](#rollout)).
- **While off:** fresh databases already start from the baseline, and old databases keep working.
- **Once on:** every release that could still be rolled back to recognises converted databases.

### 6. The equivalence check is a command; the gate is opt-in

- **The check** ([Generating a baseline](#generating-a-baseline)) runs only when invoked, because it needs permission to create databases.
- **With the gate on** (`[migrate] require-rollup-check = true` in `sqlx.toml`), `migrate!()` and `sqlx migrate run` refuse a baseline file without a matching checksum in `BASELINE`. Editing a baseline file after the check then fails the build until the check passes again.
- **With the gate off,** the default, `BASELINE` still catches stray files (decision 4).

### 7. One rollup step at a time

- **One folder.** There is only ever one `.old/`. A database two rollups behind recovers by running each intermediate release in order.
- **No table change.** The history table gets no new column or table.
- **Later.** An `.old/` holding its own `.old/` would allow chained rollups.

### 8. One planner, under the existing lock

A pure function in sqlx-core takes the applied rows, the new set, the old set and `BASELINE`, and returns the plan. It needs no database, so every case is a unit test. `Migrator::run_direct`, the CLI `run`, `info`, `revert` and `Migrator::undo` all call it.

- **Static checks run before the lock.** Stray files and missing checksums are found before `lock()`, so new refusals don't add exits that leave the lock held. Releasing the lock on every error is [PR 4539](https://github.com/transact-rs/sqlx/pull/4539); CLI locking is [PR 4520](https://github.com/transact-rs/sqlx/pull/4520).
- **`run_to(target)`.** `target` is a new-set version. On an old database, a target below the threshold is refused (`RollupTargetBelowThreshold`); otherwise catch-up and conversion run first.
- **`skip(target)`.** On an old database it records the missing old migrations as applied, converts if `convert` is on, then records new files up to `target`.
- **`--dry-run`.** Prints the plan, including "would convert" and the rows it would delete, and writes nothing. The CLI checks `--target-version` only after planning.
- **Revert and undo** never go below the threshold, whether or not the database has converted. `--target-version 0` reverts down to the threshold; an explicit target below it returns `RevertPastRollup`.

## Other tools

Prisma, Rails and Alembic have no consolidation feature, so most of their cells are empty.

| | Django | Flyway | Atlas | Prisma | Rails | Alembic |
|---|---|---|---|---|---|---|
| Consolidation | `squashmigrations` writes a migration that `replaces` the originals | `B` baseline migrations | `migrate checkpoint` (paid in the CLI) | `migrate resolve --applied` records a new baseline ([`sql_migration_persistence.rs` L45](https://github.com/prisma/prisma-engines/blob/d1b3f377ca835d73fd50954a5e22128b9ebdd6b8/schema-engine/connectors/sql-schema-connector/src/sql_migration_persistence.rs#L45)) | New databases load `schema.rb` or `structure.sql`; old files may be deleted ([guide](https://github.com/rails/rails/blob/e21ce574215a77446a1f22de743b52f6de464117/guides/source/active_record_migrations.md?plain=1#L1726-L1728)) | `create_all`, then `stamp head` ([cookbook](https://github.com/sqlalchemy/alembic/blob/c18f7eb2bd34719f358cc9e1e243b28338a52adf/docs/build/cookbook.rst#L17)) |
| Old history rows (1) | Kept; `migrate --prune` removes them later ([`migrate.py` L190](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/core/management/commands/migrate.py#L190)) | Kept; deleted files need `*:missing` or `repair` ([`MigrationInfoImpl.java` L239-L252](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/internal/info/MigrationInfoImpl.java#L239-L252)) | Kept; existing databases skip checkpoints ([`migrate.go` L731-L763](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/sql/migrate/migrate.go#L731-L763)) | Kept | Kept; the dump inserts every version ([`schema_statements.rb` L2063](https://github.com/rails/rails/blob/e21ce574215a77446a1f22de743b52f6de464117/activerecord/lib/active_record/connection_adapters/abstract/schema_statements.rb#L2063)) | Head only; `stamp` overwrites it ([`command.py` L729](https://github.com/sqlalchemy/alembic/blob/c18f7eb2bd34719f358cc9e1e243b28338a52adf/alembic/command.py#L729)) |
| Recognising the old history (2) | Each replaced name: all, none or some applied ([`loader.py` L250-L272](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/db/migrations/loader.py#L250-L272)) | A `B` file is ignored once any history exists ([`BaselineResolvedMigration.java` L71-L73](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/api/migration/baseline/BaselineResolvedMigration.java#L71-L73)) | By revision; checkpoints are never pending on existing databases | | | |
| Database behind the cut (3) | Runs the remaining originals ([`graph.py` L161-L196](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/db/migrations/graph.py#L161-L196)); fatal once they are deleted ([`loader.py` L312-L341](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/db/migrations/loader.py#L312-L341)) | Runs the remaining `V` files; stranded once they are deleted | Runs the originals kept beside the checkpoint | | | |
| Which files stand for the old ones (4) | An explicit `replaces` list | One `B` version; a lower file added later fails `validate` ([`MigrationInfoImpl.java` L261-L278](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/internal/info/MigrationInfoImpl.java#L261-L278)) | One checkpoint file ([`dir.go` L272-L273](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/sql/migrate/dir.go#L272-L273)) | | | |
| Rollout (5) | Ship the squash beside the originals to every instance, then remove the originals ([`migrations.txt` L813-L826](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/docs/topics/migrations.txt#L813-L826)) | History is never rewritten, so a rollback is unaffected | History is never rewritten, so a rollback is unaffected | | | |
| Producing the baseline | Optimizer over migration operations | Written by hand; `generate` is paid | Replay, inspect, diff ([`cmdapi.go` L649](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/cmd/atlas/internal/cmdapi/cmdapi.go#L649)) | `migrate diff --from-empty --to-schema-datamodel` | A dump per adapter: `pg_dump`, `mysqldump`, `sqlite3` ([`database_tasks.rb` L84-L87](https://github.com/rails/rails/blob/e21ce574215a77446a1f22de743b52f6de464117/activerecord/lib/active_record/tasks/database_tasks.rb#L84-L87)) | From the models |
| Equivalence check (6) | None ([`squashmigrations.py`](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/core/management/commands/squashmigrations.py)) | `check -changes` is paid ([stub](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/internal/proprietaryStubs/CheckCommandExtensionStub.java)) | Manual `schema diff` | `migrate diff --exit-code` ([`diff.rs` L78-L85](https://github.com/prisma/prisma-engines/blob/d1b3f377ca835d73fd50954a5e22128b9ebdd6b8/schema-engine/commands/src/commands/diff.rs#L78-L85)) | By convention: `git diff --exit-code` on the dump in CI | None |
| Several consolidations (7) | Nested `replaces` | Several `B` files; the latest at or below the target ([`MigrationInfoServiceImpl.java` L269-L290](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/internal/info/MigrationInfoServiceImpl.java#L269-L290)) | Only the first checkpoint applies ([`migrate.go` L719-L727](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/sql/migrate/migrate.go#L719-L727)) | | | |
| Migration lock (8) | None | `pg_try_advisory_lock` ([`PostgreSQLAdvisoryLockTemplate.java` L107](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-database/flyway-database-postgresql/src/main/java/org/flywaydb/database/postgresql/PostgreSQLAdvisoryLockTemplate.java#L107)) | Advisory lock ([`driver.go` L153](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/sql/postgres/driver.go#L153)) | `pg_advisory_lock` ([`postgres.rs` L377](https://github.com/prisma/prisma-engines/blob/d1b3f377ca835d73fd50954a5e22128b9ebdd6b8/schema-engine/connectors/sql-schema-connector/src/flavour/postgres.rs#L377)) | Advisory lock ([`migration.rb` L1647](https://github.com/rails/rails/blob/e21ce574215a77446a1f22de743b52f6de464117/activerecord/lib/active_record/migration.rb#L1647)) | None |

## Generating a baseline

```mermaid
flowchart LR
    O[.old/ files] --> R[Replay on scratch DB A]
    R --> D[dump_database:<br/>schema, data, post_data]
    D --> F[1_schema.sql<br/>2_seed.sql<br/>3_constraints.sql]
    F --> S[Build scratch DB B]
    S --> C{Objects and rows of A and B equal?}
    C -- yes --> W[Write BASELINE checksums]
    C -- no --> E[Report the differences]
```

`sqlx migrate rollup` generates the files and then runs the check. `sqlx migrate rollup check` runs the check alone. The scratch databases are created and dropped through `MigrateDatabase`.

**Three parts, in load order:** schema, then seed rows, then indexes, constraints and triggers.
- **Seed rows.** Database A holds only what the migrations wrote, so its data section is exactly the seed data.
- **Load order.** Rows load before constraints, so foreign-key order never matters.

**How each driver reads its schema.** Core defines `MigrateDatabase::dump_database`. The `Any` driver forwards it through `AnyMigrateDatabase` ([`driver.rs` L66-L79](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/any/driver.rs#L66-L79)), which is how the CLI reaches it.

| Driver | Source | Handling |
|---|---|---|
| sqlx-postgres | `pg_dump --dbname=<URL> --no-owner --column-inserts --exclude-table=<configured table-name> --section=pre-data\|data\|post-data` | see below |
| sqlx-mysql | `SHOW CREATE TABLE/VIEW/TRIGGER/PROCEDURE/FUNCTION` and `SELECT`, in-process | `SHOW CREATE TABLE` keeps foreign keys inline, so the schema and data parts run under `SET FOREIGN_KEY_CHECKS=0`; `AUTO_INCREMENT=n` and `DEFINER=` clauses are removed; DDL commits implicitly, so a MySQL baseline is not atomic |
| sqlx-sqlite | `sqlite_master.sql` and `SELECT`, in-process | `sqlite_*` tables and virtual-table shadow tables (`PRAGMA table_list` type `shadow`) are skipped; `sqlite_sequence` rows are written so `AUTOINCREMENT` counters match |
| Other drivers | Their own choice | The default body returns `MigrateError::DumpNotSupported` |

**Postgres output rewritten so sqlx can run it inside its transaction:**

| Concern | Handling |
|---|---|
| Binary missing or too old | Check that it exists and that its major version is at least the server's; otherwise stop, naming the path |
| TLS and other connection options | The full connection URL goes to `--dbname`; tested with the `client-cert` setup |
| Failures | A non-zero exit stops the command, with `pg_dump`'s stderr shown unchanged |
| `\restrict`, `\unrestrict` (15.14, 16.10 and 17.6 onward) and version comments | Removed |
| Session `SET` statements | Rewritten to `SET LOCAL` |
| `set_config('search_path', '', false)` | Each file first saves the session value (`set_config('sqlx.saved_search_path', current_setting('search_path'), true)`), runs with `set_config('search_path', '', true)`, and restores the saved value at the end. The history row is inserted unqualified, so a schema-per-tenant `search_path` set in `after_connect` survives |

**The check** compares the two databases object by object (kind, schema, name, definition) and row by row. Postgres reprints some expressions after a restore, such as equivalent `CHECK` constraints. A definition that differs only in printing can be accepted by listing the object in an `accept` line in `BASELINE`, which keeps the accepted differences visible in review.

**Reported to the author, left for them to resolve:**

| Case | Why |
|---|---|
| Seed values computed from `now()` | The dump freezes them at generation time |
| Unique indexes whose creation order matters | `pg_dump` sorts them by name; Postgres reports the first one violated, and application code may map index names to errors |
| Retired files containing `CREATE ROLE`, `CREATE TABLESPACE`, `ALTER DATABASE … SET` or `ALTER SYSTEM` | Objects and settings outside the database are not in a database dump; the generator scans for these statements and lists the files |

## API

| Item | Default or compatibility |
|---|---|
| `Migrate::convert_rollup(table_name, old_versions, expected_rows, baseline)` | Default body returns `MigrateError::RollupNotSupported`, as `skip` does ([`migrate.rs` L83-L89](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migrate.rs#L83-L89)); forwarded by `AnyConnection` like `skip` ([`any/migrate.rs` L103](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/any/migrate.rs#L103)) |
| `MigrateDatabase::dump_database(url, table_name) -> Result<Dump, sqlx::Error>`, `Dump { schema, data, post_data }` | Default body returns `Error::Migrate(MigrateError::DumpNotSupported)`; new entry in `AnyMigrateDatabase` |
| `Migrator::new(path)` | Also reads `.old/` and `BASELINE` when present |
| `Migrator::set_rollup(old: Vec<Migration>, baseline: Baseline)` | For custom `MigrationSource`s and `with_migrations`, whose single list can't carry the old set |
| Hidden `Migrator` fields for the old set and `BASELINE` | Semver-exempt; `migrate!()` keeps emitting `..Migrator::DEFAULT` ([`migrate.rs` L136-L142](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-macros-core/src/migrate.rs#L136-L142)) |
| `Migration` | Unchanged; its fields are public and built by struct literal ([`migration.rs` L9-L17](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migration.rs#L9-L17)) |
| `MigrateError::{RollupNotSupported, DumpNotSupported, RollupStray(i64), RollupUnchecked(i64), RollupTargetBelowThreshold(i64), RevertPastRollup(i64)}` | The enum is `#[non_exhaustive]` |
| `[migrate] require-rollup-check` in `sqlx.toml` | Off by default |
| A migrations folder without `.old/` | Behaves exactly as today |

## CLI

| Command | Effect |
|---|---|
| `sqlx migrate rollup --through <version> [--start 1]` | Moves files up to `--through` into `.old/`, generates the baseline, runs the check and writes `BASELINE` with `convert false` |
| `sqlx migrate rollup check` | Re-runs the check and rewrites the `BASELINE` checksums on success |
| `sqlx migrate info` | Shows each row as new, old or unknown, and the plan |
| `sqlx migrate add` | Infers versioning and file type from the files outside `BASELINE`, falling back to `.old/`; without this, a baseline numbered 1, 2, 3 would switch inference to sequential versions ([`opt.rs` L577-L596](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-cli/src/opt.rs#L577-L596)) |

## Tests

| Layer | Cases |
|---|---|
| Planner unit tests (sqlx-core) | fresh; foreign rows only; current; old complete; old behind; mixed history; `convert` off and on; row in neither set; checksum mismatch; checksum under `ignored-chars`; verbatim copies; stray file; `run_to` below the threshold; `skip` on an old database; `undo` and revert to 0 |
| `tests/{postgres,mysql,sqlite}/migrate.rs` | each planner case against a real database; conversion leaves the `BASELINE` rows and the rows above the threshold; stale plan rolled back and replanned (two migrators at once, and SQLite without a lock); crash before `COMMIT`; custom `table-name`; Postgres `search_path` set in `after_connect` |
| `tests/ui` compile-fail | stray file below the threshold; `require-rollup-check` with a missing or wrong checksum |
| `sqlx-cli/tests` | `rollup` on fixture folders for each driver; `check` reporting a difference and honouring `accept`; `info` and `--dry-run` output; `add` inference after a rollup; `pg_dump` missing or too old; TLS `client-cert` setup; MySQL foreign keys, `AUTO_INCREMENT` and `DEFINER`; SQLite FTS shadow tables |

## Phases

| Phase | Content |
|---|---|
| 1. Runtime | `.old/` and `BASELINE` in the resolver and `migrate!()`; `Migrator::set_rollup`; the planner; `convert_rollup` for Postgres, MySQL, SQLite and `Any`; CLI `run`, `info`, `revert` and `add`. Usable with a hand-written baseline |
| 2. Generator and check | `dump_database` for each driver and in `AnyMigrateDatabase`; `sqlx migrate rollup` and `rollup check` |
| 3. Gate | `require-rollup-check` |

## Open questions

1. A keep-rows mode, for teams that may not delete history rows: existing rows stay, and the baseline is recorded with `skip`.
2. Names. `.old/` and `BASELINE`, or a folder without a leading dot: some Docker contexts and packaging rules drop dot-folders.
3. Whether `require-rollup-check` becomes the default once the dump code is proven.
4. One baseline file per database object instead of three files in load order.
5. Chained rollups (decision 7).
6. Whether a non-atomic MySQL baseline is acceptable, or MySQL should apply the baseline as one file per statement group so a failure is resumable.
