# Migration rollups

A rollup replaces a long run of migrations with a few baseline files that produce the same database. New databases run the baseline. Existing databases have their history rows swapped for the baseline's rows in one transaction, under the migration lock, after sqlx has checked that they applied every migration the baseline replaces. The old files move to `migrations/.old/`, and are deleted once every database has converted.

## Contents

1. [Problem](#problem)
2. [Layout](#layout)
3. [Run time](#run-time)
4. [Decisions](#decisions)
5. [Other tools](#other-tools)
6. [Generating a baseline](#generating-a-baseline)
7. [API](#api)
8. [CLI](#cli)
9. [Tests](#tests)
10. [Phases](#phases)
11. [Open questions](#open-questions)

## Problem

- `migrations/` grows without bound.
- A fresh database replays every migration: `ALTER`s of tables that a later migration drops, and data fixes that touch no rows. Test databases created by `#[sqlx::test]` pay this cost on every run.
- sqlx cannot consolidate migrations:
  - `_sqlx_migrations` stores a SHA-384 per applied file ([`migration.rs` L86-L88](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migration.rs#L86-L88));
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
├── 20261210093000_add_tags.sql  written after the rollup; runs everywhere
└── .old/
    ├── BASELINE
    ├── 20250101000000_init.sql  the retired set, unchanged; embedded by migrate!()
    ├── …
    └── 20261201120000_last.sql
```

`migrations/.old/BASELINE`, written by `sqlx migrate rollup`:

```toml
# The new-set files that together equal the end state of the files in this folder.
# The highest version listed is the threshold: every new file at or below it must be listed here.
[[baseline]]
version = 1
checksum = "8c6f…"   # SHA-384 of 1_schema.sql; written only by a passing `sqlx migrate rollup check`

[[baseline]]
version = 2
checksum = "41d0…"

[[baseline]]
version = 3
checksum = "e7a2…"
```

The resolver skips subdirectories of the migrations folder ([`source.rs` L206-L209](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/source.rs#L206-L209)). A sqlx version without rollup support therefore sees only the new set.

## Run time

```mermaid
flowchart TD
    A[Take the migration lock] --> B{Any applied rows?}
    B -- no --> F[Fresh: run the new set]
    B -- yes --> C{Every row matches the new set<br/>by version and checksum?}
    C -- yes --> N[Current: run pending new migrations]
    C -- no --> D{.old present and every row<br/>matches the old set?}
    D -- no --> X[Refuse: name the first row<br/>that fits neither set]
    D -- yes --> E[Apply missing old migrations]
    E --> G[One transaction: delete the old set's rows,<br/>insert the BASELINE rows]
    G --> N
```

| Case | Applied rows | Result |
|---|---|---|
| Fresh | None | Baseline and later files run |
| Current | All in the new set | Pending new files run (fast path) |
| Old, complete | All in the old set, none missing | Converted, then pending new files run |
| Old, behind | All in the old set, some missing | Missing old files run, then the database is converted |
| Neither | A row in neither set, or a checksum that differs | `VersionMissing` or `VersionMismatch`, naming the version |
| Old, `.old/` deleted | Old-set rows only | `VersionMissing`; recover by running a release that still has `.old/` |

The conversion is one transaction on the history table:

```sql
BEGIN;
DELETE FROM _sqlx_migrations WHERE version IN (/* old-set versions */);
INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
VALUES /* one row per BASELINE entry: the new file's checksum, execution_time -1 */;
COMMIT;
```

```mermaid
sequenceDiagram
    participant App as Application (Migrator::run)
    participant DB as Database
    App->>DB: lock (pg_advisory_lock / GET_LOCK)
    App->>DB: SELECT version, checksum FROM _sqlx_migrations
    Note over App: planner: old set, complete
    App->>DB: BEGIN
    App->>DB: DELETE old-set versions
    App->>DB: INSERT BASELINE rows
    App->>DB: COMMIT
    App->>DB: apply pending new migrations
    App->>DB: unlock
```

- **A second instance** waits on the lock, then reads the converted history and takes the fast path.
- **A crash before `COMMIT`** leaves the database on the old set, and the next start converts it.

## Decisions

### 1. Old history rows are replaced

On conversion, the old set's rows are deleted and the baseline's rows inserted, in one transaction.

- **Why not keep them.** sqlx rejects applied rows it does not know about (`VersionMissing`). Keeping the old rows would mean shipping the retired checksums in every build until another command removed them.
- **Version numbers.** Kept rows would also occupy their version numbers, which would stop the new set from starting again at 1.
- **Works on every driver.** The transaction touches only the history table, as plain DML.

### 2. A database is recognised by every row, new set first

Every applied row is matched by version and checksum:
1. **New set.** If every row is in the new set, the database is current.
2. **Old set.** Otherwise, if every row is in the old set, it is old.
3. **Neither.** Otherwise sqlx refuses, naming the first row that fits neither set.

- **Verbatim copies.** Say old files 1–3 were copied unchanged into the new set and a database has only rows 1–3. It counts as current and runs new files 4 up to the threshold, which lead to the same end state.
- **Other migrators.** Conversion deletes exactly the old set's versions, so other migrators sharing the same table keep their rows ([issue 1189](https://github.com/transact-rs/sqlx/issues/1189)). Rows unknown to both sets are tolerated only with `ignore_missing`, as today.

### 3. A database behind the cut catches up while `.old/` exists

- **While `.old/` holds the old files.** A database missing some of them runs them first, each in its own transaction (`-- no-transaction` is respected), then converts.
- **After `.old/` is deleted.** An old database gets `VersionMissing`.
- **Recovery.** Run the migrator of a release that still has `.old/` (the old build, or `sqlx migrate run` from that release's checkout), then the current release. Applying the old SQL by hand writes no history rows.

### 4. `BASELINE` lists its files

`BASELINE` lists the version of every new file that belongs to the baseline. The threshold is the highest listed version. Conversion inserts exactly the listed rows.

- **The check.** `migrate!()` and the CLI fail when a new file at or below the threshold is not listed.
- **What it catches.** A branch that started before the rollup and merges after it carries a file that sorts below a timestamped baseline. Without the check, old databases would record that file as applied without running it, fresh databases would run it, and nothing would report the difference.
- **Where it matters.** Baselines numbered from 1 never hit this case, so the check is for timestamped baselines.

### 5. Each driver produces its own dump

Core defines `MigrateDatabase::dump_database`, which returns three parts. Each driver implements it in the way that fits its database:

| Driver | Source of the DDL | Reason |
|---|---|---|
| sqlx-postgres | `pg_dump` | Postgres has no `SHOW CREATE`; `pg_dump` ships with the server and covers every object type |
| sqlx-mysql | `SHOW CREATE TABLE/VIEW/TRIGGER/PROCEDURE/FUNCTION`, in-process | The server writes the DDL itself |
| sqlx-sqlite | `sqlite_master.sql`, in-process | SQLite stores each `CREATE` statement as written |
| Other drivers | Their own choice | The default body returns `DumpNotSupported` |

sqlx-cli already runs an external binary, `cargo`, for `sqlx prepare` ([`prepare.rs` L185](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-cli/src/prepare.rs#L185)).

### 6. The equivalence check is a command; the gate is opt-in

`sqlx migrate rollup check` does three things:
1. Replays `.old/` into one scratch database, and the baseline into another.
2. Dumps both and compares them.
3. On success, writes the baseline checksums into `BASELINE`.

Generation runs the same check as its last step.

- **With the gate on** (`[migrate] require-rollup-check = true` in `sqlx.toml`), `migrate!()` and `sqlx migrate run` refuse a baseline whose files lack a matching checksum in `BASELINE`. Editing a baseline file after the check then fails the build until the check passes again.
- **With the gate off,** the default, the version list in `BASELINE` still catches stray files (decision 4).
- **Permissions.** The check needs permission to create databases, so it runs only when invoked, never when the application starts.

### 7. One rollup step at a time

- **One `.old/` folder at a time.** A database two rollups behind fails with `VersionMissing`, and the recovery is to run each intermediate release in order.
- **No schema change.** The history table gets no new column or table.
- **Later.** An `.old/` folder could itself contain an `.old/`, with the same rule applied recursively. That extension is not part of this design.

### 8. One planner, called under the existing lock

A pure function in sqlx-core takes the applied rows, the new set, the old set and `BASELINE`. It returns one of four outcomes:
- fresh;
- current;
- catch up, then convert;
- refuse, naming the version.

**Who calls it:**
- `Migrator::run_direct`, after `lock()` ([`migrator.rs` L237](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migrator.rs#L237)).
- `sqlx migrate run` and `sqlx migrate info`, which call the same function.

**Related changes:**
- **The CLI's own run loop is unchanged.** CLI locking is [PR 4520](https://github.com/transact-rs/sqlx/pull/4520); releasing the lock after a failure is [PR 4539](https://github.com/transact-rs/sqlx/pull/4539).
- **Revert stops at the threshold.** `sqlx migrate revert` to a target below it is refused.

## Other tools

| | Django | Flyway | Atlas | Prisma | Rails | Alembic |
|---|---|---|---|---|---|---|
| Consolidation | `squashmigrations` writes a migration that `replaces` the originals | `B` baseline migrations | `migrate checkpoint` (paid in the CLI) | None; `migrate resolve --applied` records a new baseline ([`sql_migration_persistence.rs` L45](https://github.com/prisma/prisma-engines/blob/d1b3f377ca835d73fd50954a5e22128b9ebdd6b8/schema-engine/connectors/sql-schema-connector/src/sql_migration_persistence.rs#L45)) | None; new databases load `schema.rb` or `structure.sql`, old files may be deleted ([guide](https://github.com/rails/rails/blob/e21ce574215a77446a1f22de743b52f6de464117/guides/source/active_record_migrations.md?plain=1#L1726-L1728)) | None; `create_all` then `stamp head` ([cookbook](https://github.com/sqlalchemy/alembic/blob/c18f7eb2bd34719f358cc9e1e243b28338a52adf/docs/build/cookbook.rst#L17)) |
| Old history rows (decision 1) | Kept; `migrate --prune` removes them later ([`migrate.py` L190](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/core/management/commands/migrate.py#L190)) | Kept; deleted files need `*:missing` or `repair` ([`MigrationInfoImpl.java` L239-L252](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/internal/info/MigrationInfoImpl.java#L239-L252)) | Kept; existing databases skip checkpoints ([`migrate.go` L731-L763](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/sql/migrate/migrate.go#L731-L763)) | Kept | Kept; the dump inserts every version ([`schema_statements.rb` L2063](https://github.com/rails/rails/blob/e21ce574215a77446a1f22de743b52f6de464117/activerecord/lib/active_record/connection_adapters/abstract/schema_statements.rb#L2063)) | Head only; `stamp` overwrites it ([`command.py` L729](https://github.com/sqlalchemy/alembic/blob/c18f7eb2bd34719f358cc9e1e243b28338a52adf/alembic/command.py#L729)) |
| Recognising the old history (decision 2) | Each replaced name: all, none or some applied ([`loader.py` L250-L272](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/db/migrations/loader.py#L250-L272)) | A `B` file is ignored once any history exists ([`BaselineResolvedMigration.java` L71-L73](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/api/migration/baseline/BaselineResolvedMigration.java#L71-L73)) | By revision; checkpoints never pending on existing databases | — | — | — |
| Database behind the cut (decision 3) | Runs the remaining originals ([`graph.py` L161-L196](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/db/migrations/graph.py#L161-L196)); fatal once they are deleted ([`loader.py` L312-L341](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/db/migrations/loader.py#L312-L341)) | Runs the remaining `V` files; stranded once they are deleted | Runs the originals beside the checkpoint | — | — | — |
| Which files stand for the old ones (decision 4) | An explicit `replaces` list | One `B` version; a lower file added later fails `validate` ([`MigrationInfoImpl.java` L261-L278](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/internal/info/MigrationInfoImpl.java#L261-L278)) | One checkpoint file ([`dir.go` L272-L273](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/sql/migrate/dir.go#L272-L273)) | — | — | — |
| Producing the baseline (decision 5) | Optimizer over migration operations | Written by hand; `generate` is paid | Replay, inspect, diff ([`cmdapi.go` L649](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/cmd/atlas/internal/cmdapi/cmdapi.go#L649)) | `migrate diff --from-empty --to-schema-datamodel` | A dump per adapter: `pg_dump`, `mysqldump`, `sqlite3` ([`database_tasks.rb` L84-L87](https://github.com/rails/rails/blob/e21ce574215a77446a1f22de743b52f6de464117/activerecord/lib/active_record/tasks/database_tasks.rb#L84-L87)) | From the models |
| Equivalence check (decision 6) | None ([`squashmigrations.py`](https://github.com/django/django/blob/6627fe5101667a292bc47f62f37edc49eb593207/django/core/management/commands/squashmigrations.py)) | `check -changes` is paid ([stub](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/internal/proprietaryStubs/CheckCommandExtensionStub.java)) | Manual `schema diff` | `migrate diff --exit-code` ([`diff.rs` L78-L85](https://github.com/prisma/prisma-engines/blob/d1b3f377ca835d73fd50954a5e22128b9ebdd6b8/schema-engine/commands/src/commands/diff.rs#L78-L85)) | By convention: `git diff --exit-code` on the dump in CI | None |
| Several consolidations (decision 7) | Nested `replaces` | Several `B` files; the latest at or below the target ([`MigrationInfoServiceImpl.java` L269-L290](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-core/src/main/java/org/flywaydb/core/internal/info/MigrationInfoServiceImpl.java#L269-L290)) | Only the first checkpoint applies ([`migrate.go` L719-L727](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/sql/migrate/migrate.go#L719-L727)) | — | — | — |
| Migration lock (decision 8) | None | `pg_try_advisory_lock` ([`PostgreSQLAdvisoryLockTemplate.java` L107](https://github.com/flyway/flyway/blob/106acda188f75d033976f0eb41025de376667122/flyway-database/flyway-database-postgresql/src/main/java/org/flywaydb/database/postgresql/PostgreSQLAdvisoryLockTemplate.java#L107)) | Advisory lock ([`driver.go` L153](https://github.com/ariga/atlas/blob/ebac23a152204aef7b769e7239a27e4fb53e9026/sql/postgres/driver.go#L153)) | `pg_advisory_lock` ([`postgres.rs` L377](https://github.com/prisma/prisma-engines/blob/d1b3f377ca835d73fd50954a5e22128b9ebdd6b8/schema-engine/connectors/sql-schema-connector/src/flavour/postgres.rs#L377)) | Advisory lock ([`migration.rb` L1647](https://github.com/rails/rails/blob/e21ce574215a77446a1f22de743b52f6de464117/activerecord/lib/active_record/migration.rb#L1647)) | None |

## Generating a baseline

```mermaid
flowchart LR
    O[.old/ files] --> R[Replay on scratch DB A]
    R --> D[dump_database:<br/>schema, data, post_data]
    D --> F[1_schema.sql<br/>2_seed.sql<br/>3_constraints.sql]
    F --> S[Build scratch DB B]
    S --> C{Dumps of A and B equal?}
    C -- yes --> W[Write BASELINE with checksums]
    C -- no --> E[Report the differences]
```

**Three parts, in load order:** the schema, then the seed rows, then indexes, constraints and triggers.
- **Seed rows.** Scratch database A holds only what the migrations wrote, so its data section is exactly the seed data.
- **Load order.** Rows go in before constraints, so foreign-key order never matters.

**The Postgres implementation:**

```text
pg_dump --dbname=<full connection URL> --no-owner --column-inserts \
        --exclude-table='*._sqlx_migrations' --section=pre-data|data|post-data
```

| Concern | Handling |
|---|---|
| Binary missing or too old | Check that it exists and that its major version is at least the server's; otherwise stop, naming the path |
| TLS and other connection options | The full connection URL goes to `--dbname`, TLS parameters included; tested with the `client-cert` setup |
| Failures | A non-zero exit stops the command, with `pg_dump`'s stderr shown unchanged |
| `\restrict` and `\unrestrict` lines (15.14, 16.10 and 17.6 onward) | Removed |
| Session `SET` statements | Rewritten to `SET LOCAL`, so they stay inside sqlx's transaction |
| `search_path` emptied by `pg_dump` | Restored at the end of each file, because sqlx records its history row unqualified |
| Version comments | Removed |

**Reported to the author, left for them to resolve:**

| Case | Why |
|---|---|
| Seed values computed from `now()` | The dump freezes them at generation time |
| `CREATE INDEX CONCURRENTLY` in the retired files | Not allowed in a transaction; the dump writes plain `CREATE INDEX` |
| Unique indexes whose creation order matters | `pg_dump` sorts them by name; Postgres reports the first one violated, and application code may map index names to errors |
| `CHECK` expressions that print differently after a restore | Equivalent expressions can show up as a difference in the check |

## API

| Item | Default or compatibility |
|---|---|
| `Migrate::convert_rollup(table_name, old_versions, baseline)` | Default body returns `MigrateError::RollupNotSupported`, as `skip` does ([`migrate.rs` L83-L89](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migrate.rs#L83-L89)) |
| `MigrateDatabase::dump_database(url) -> Dump { schema, data, post_data }` | Default body returns `MigrateError::DumpNotSupported` |
| Hidden `Migrator` fields for the old set and `BASELINE` | The fields are semver-exempt; `migrate!()` keeps emitting `..Migrator::DEFAULT` ([`migrate.rs` L136-L142](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-macros-core/src/migrate.rs#L136-L142)) |
| `Migration` | Unchanged: its fields are public and built by struct literal ([`migration.rs` L9-L17](https://github.com/transact-rs/sqlx/blob/8d44fea7e6dc80c91b4b7811f269bd38818b19e3/sqlx-core/src/migrate/migration.rs#L9-L17)) |
| `MigrateError::{RollupNotSupported, DumpNotSupported, RollupStray(i64), RollupUnchecked(i64), RevertPastRollup(i64)}` | The enum is `#[non_exhaustive]` |
| `[migrate] require-rollup-check` in `sqlx.toml` | Off by default |
| A migrations folder without `.old/` | Behaves exactly as today |

## CLI

| Command | Effect |
|---|---|
| `sqlx migrate rollup --through <version> [--start 1]` | Moves files up to `--through` into `.old/`, replays them on a scratch database, writes the three baseline files, runs the check, writes `BASELINE` |
| `sqlx migrate rollup check` | Builds scratch databases from `.old/` and from the baseline, compares their dumps, and rewrites the `BASELINE` checksums on success |
| `sqlx migrate info` | Shows each row as new, old or unknown, and whether the database will be converted |
| `sqlx migrate run` | Uses the planner, with the same behaviour as `Migrator::run` |

## Tests

| Layer | Cases |
|---|---|
| Planner unit tests (sqlx-core) | fresh; current; old complete; old behind; row in neither set; checksum mismatch; verbatim copies; `ignore_missing` with a foreign row; stray file below the threshold |
| `tests/{postgres,mysql,sqlite}/migrate.rs` | each case above against a real database; conversion leaves exactly the `BASELINE` rows; conversion followed by a later file; crash before `COMMIT`; two migrators started together |
| `tests/ui` compile-fail | stray file below the threshold; `require-rollup-check` with a missing or wrong checksum |
| `sqlx-cli/tests` | `rollup` on fixture folders; `check` reporting a difference; `info` output; `revert` below the threshold refused; `pg_dump` missing or too old; TLS `client-cert` setup |

## Phases

| Phase | Content |
|---|---|
| 1. Runtime | `.old/` and `BASELINE` in the resolver and `migrate!()`; the planner; `convert_rollup` for Postgres, MySQL, SQLite and `Any`; CLI `run` and `info`; the revert guard. Usable with a hand-written baseline |
| 2. Generator and check | `dump_database` per driver; `sqlx migrate rollup` and `rollup check` |
| 3. Gate | `require-rollup-check` |

## Open questions

1. A keep-rows mode, for teams that may not delete history rows: existing rows stay, and the baseline is recorded with `skip`.
2. Names: `.old/` and `BASELINE`.
3. Whether `require-rollup-check` becomes the default once the dump code is proven.
4. One baseline file per database object instead of three files in load order.
5. Chained rollups (decision 7).
