use crate::config::Config;
use crate::opt::{AddMigrationOpts, ConnectOpts, MigrationSourceOpt};
use anyhow::{bail, Context};
use console::style;
use sqlx::migrate::{
    AppliedMigration, Baseline, Dump, Migrate, MigrateDatabase, MigrateError, Migration,
    MigrationType, Migrator,
};
use sqlx::{Any, AnyConnection, Connection};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::fs::{self, File};
use std::path::Path;
use std::time::Duration;

pub async fn add(opts: AddMigrationOpts) -> anyhow::Result<()> {
    let config = opts.config.load_config().await?;

    let source = opts.source.resolve_path(&config);

    fs::create_dir_all(source).context("Unable to create migrations directory")?;

    let mut migrator = opts.source.resolve(&config).await?;

    // infer from the files written after a rollup, falling back to the ones it replaced
    if let Some(baseline) = migrator.baseline()? {
        let after: Vec<Migration> = migrator
            .iter()
            .filter(|m| m.version > baseline.threshold())
            .cloned()
            .collect();
        migrator.migrations = if after.is_empty() {
            migrator.old_migrations.clone()
        } else {
            after.into()
        };
    }

    let version_prefix = opts.version_prefix(&config, &migrator);

    if opts.reversible(&config, &migrator) {
        create_file(
            source,
            &version_prefix,
            &opts.description,
            MigrationType::ReversibleUp,
        )?;
        create_file(
            source,
            &version_prefix,
            &opts.description,
            MigrationType::ReversibleDown,
        )?;
    } else {
        create_file(
            source,
            &version_prefix,
            &opts.description,
            MigrationType::Simple,
        )?;
    }

    // if the migrations directory is empty
    let has_existing_migrations = fs::read_dir(source)
        .map(|mut dir| dir.next().is_some())
        .unwrap_or(false);

    if !has_existing_migrations {
        let quoted_source = if opts.source.source.is_some() {
            format!("{source:?}")
        } else {
            "".to_string()
        };

        // Provide a link to the current version in case the details change.
        // Patch version is deliberately omitted.
        let version = if let (Some(major), Some(minor)) = (
            // Don't fail if we're not being built by Cargo
            option_env!("CARGO_PKG_VERSION_MAJOR"),
            option_env!("CARGO_PKG_VERSION_MINOR"),
        ) {
            format!("{major}.{minor}")
        } else {
            // If a version isn't available, "latest" is fine.
            "latest".to_string()
        };

        print!(
            r#"
Congratulations on creating your first migration!

Did you know you can embed your migrations in your application binary?
On startup, after creating your database connection or pool, add:

sqlx::migrate!({quoted_source}).run(<&your_pool OR &mut your_connection>).await?;

Note that the compiler won't pick up new migrations if no Rust source files have changed.
You can create a Cargo build script to work around this with `sqlx migrate build-script`.

See: https://docs.rs/sqlx/{version}/sqlx/macro.migrate.html
"#,
        );
    }

    Ok(())
}

fn create_file(
    migration_source: &str,
    file_prefix: &str,
    description: &str,
    migration_type: MigrationType,
) -> anyhow::Result<()> {
    use std::path::PathBuf;

    let mut file_name = file_prefix.to_string();
    file_name.push('_');
    file_name.push_str(&description.replace(' ', "_"));
    file_name.push_str(migration_type.suffix());

    let mut path = PathBuf::new();
    path.push(migration_source);
    path.push(&file_name);

    println!("Creating {}", style(path.display()).cyan());

    let mut file = File::create(&path).context("Failed to create migration file")?;

    std::io::Write::write_all(&mut file, migration_type.file_content().as_bytes())?;

    Ok(())
}

fn short_checksum(checksum: &[u8]) -> String {
    let mut s = String::with_capacity(checksum.len() * 2);
    for b in checksum {
        write!(&mut s, "{b:02x?}").expect("should not fail to write to str");
    }
    s
}

pub async fn info(
    config: &Config,
    migration_source: &MigrationSourceOpt,
    connect_opts: &ConnectOpts,
) -> anyhow::Result<()> {
    let migrator = migration_source.resolve(config).await?;

    let mut conn = crate::connect(config, connect_opts).await?;

    // FIXME: we shouldn't actually be creating anything here
    for schema_name in &config.migrate.create_schemas {
        conn.create_schema_if_not_exists(schema_name).await?;
    }

    conn.ensure_migrations_table(config.migrate.table_name())
        .await?;

    let applied = conn
        .list_applied_migrations(config.migrate.table_name())
        .await?;
    let applied_migrations: HashMap<_, _> = applied.iter().map(|m| (m.version, m)).collect();

    if let Some(baseline) = migrator.baseline()? {
        for migration in migrator.old_migrations.iter() {
            if !migration.migration_type.is_down_migration() {
                let status = match applied_migrations.contains_key(&migration.version) {
                    true => style("installed (replaced by rollup)").green(),
                    false => style("replaced by rollup").dim(),
                };
                println!(
                    "{}/{} {}",
                    style(migration.version).cyan(),
                    status,
                    migration.description
                );
            }
        }
        let plan = match migrator.plan_rollup(&baseline, &applied, None)? {
            None => "on the baseline history",
            Some(plan) if plan.convert => "on the replaced history; the next run converts it",
            Some(_) => "on the replaced history; set convert to true to convert it",
        };
        println!("Database is {plan}");
    }

    for migration in migrator.iter() {
        if migration.migration_type.is_down_migration() {
            // Skipping down migrations
            continue;
        }

        let applied = applied_migrations.get(&migration.version);

        let (status_msg, mismatched_checksum) = if let Some(applied) = applied {
            if applied.checksum != migration.checksum {
                (style("installed (different checksum)").red(), true)
            } else {
                (style("installed").green(), false)
            }
        } else {
            (style("pending").yellow(), false)
        };

        println!(
            "{}/{} {}",
            style(migration.version).cyan(),
            status_msg,
            migration.description
        );

        if mismatched_checksum {
            println!(
                "applied migration had checksum {}",
                short_checksum(
                    &applied
                        .map(|a| a.checksum.clone())
                        .unwrap_or_else(|| Cow::Owned(vec![]))
                ),
            );
            println!(
                "local migration has checksum {}",
                short_checksum(&migration.checksum)
            )
        }
    }

    let _ = conn.close().await;

    Ok(())
}

fn validate_applied_migrations(
    applied_migrations: &[AppliedMigration],
    migrator: &Migrator,
    ignore_missing: bool,
) -> Result<(), MigrateError> {
    if ignore_missing {
        return Ok(());
    }

    let migrations: HashSet<_> = migrator
        .iter()
        .chain(migrator.old_migrations.iter())
        .map(|m| m.version)
        .collect();

    for applied_migration in applied_migrations {
        if !migrations.contains(&applied_migration.version) {
            return Err(MigrateError::VersionMissing(applied_migration.version));
        }
    }

    Ok(())
}

pub async fn run(
    config: &Config,
    migration_source: &MigrationSourceOpt,
    connect_opts: &ConnectOpts,
    dry_run: bool,
    ignore_missing: bool,
    target_version: Option<i64>,
    skip: bool,
) -> anyhow::Result<()> {
    let migrator = migration_source.resolve(config).await?;
    let baseline = migrator.check_rollup(config.migrate.require_rollup_check)?;

    if let Some(target_version) = target_version {
        if !migrator.version_exists(target_version) {
            bail!(MigrateError::VersionNotPresent(target_version));
        }
    }

    let mut conn = crate::connect(config, connect_opts).await?;

    for schema_name in &config.migrate.create_schemas {
        conn.create_schema_if_not_exists(schema_name).await?;
    }

    conn.ensure_migrations_table(config.migrate.table_name())
        .await?;

    let version = conn.dirty_version(config.migrate.table_name()).await?;
    if let Some(version) = version {
        bail!(MigrateError::Dirty(version));
    }

    let mut applied_migrations = conn
        .list_applied_migrations(config.migrate.table_name())
        .await?;

    // a database still on the history a rollup replaced skips the baseline until converted
    let mut old_threshold = None;
    if let Some(baseline) = &baseline {
        if let Some(plan) = migrator.plan_rollup(baseline, &applied_migrations, target_version)? {
            let text = match (dry_run, skip) {
                (true, _) => "Can apply",
                (false, true) => "Skipped on request",
                (false, false) => "Applied",
            };
            let missing: Vec<_> = plan
                .missing
                .iter()
                .map(|m| (m.version, m.description.clone()))
                .collect();
            let convert = plan.convert;
            if dry_run || !convert {
                old_threshold = Some(baseline.threshold());
            }
            if !dry_run {
                applied_migrations = migrator
                    .apply_rollup(&mut conn, baseline, plan, skip)
                    .await?;
            }
            for (version, description) in missing {
                println!(
                    "{text} {}/{} {description}",
                    style(version).cyan(),
                    style("replaced").green()
                );
            }
            if convert {
                let verb = if dry_run { "Can replace" } else { "Replaced" };
                println!(
                    "{verb} the history rows of the {} replaced migrations with the baseline",
                    migrator.old_migrations.len()
                );
            }
        }
    }

    validate_applied_migrations(&applied_migrations, &migrator, ignore_missing)?;

    let latest_version = applied_migrations
        .iter()
        .filter(|m| old_threshold.is_none() || migrator.version_exists(m.version))
        .max_by(|x, y| x.version.cmp(&y.version))
        .map(|migration| migration.version)
        .unwrap_or(0);
    if let Some(target_version) = target_version {
        if target_version < latest_version {
            bail!(MigrateError::VersionTooOld(target_version, latest_version));
        }
    }

    let applied_migrations: HashMap<_, _> = applied_migrations
        .into_iter()
        .map(|m| (m.version, m))
        .collect();

    for migration in migrator.iter() {
        if migration.migration_type.is_down_migration()
            || old_threshold.is_some_and(|t| migration.version <= t)
        {
            // Skipping down migrations, and the baseline of an unconverted database
            continue;
        }

        match applied_migrations.get(&migration.version) {
            Some(applied_migration) => {
                if migration.checksum != applied_migration.checksum {
                    bail!(MigrateError::VersionMismatch(migration.version));
                }
            }
            None => {
                let exceeds_target =
                    target_version.is_some_and(|target_version| migration.version > target_version);

                let elapsed = if dry_run || exceeds_target {
                    Duration::new(0, 0)
                } else if skip {
                    conn.skip(config.migrate.table_name(), migration).await?;
                    Duration::new(0, 0)
                } else {
                    conn.apply(config.migrate.table_name(), migration).await?
                };
                let text = if exceeds_target {
                    "Skipped"
                } else if dry_run {
                    "Can apply"
                } else if skip {
                    "Skipped on request"
                } else {
                    "Applied"
                };

                println!(
                    "{} {}/{} {} {}",
                    text,
                    style(migration.version).cyan(),
                    style(migration.migration_type.label()).green(),
                    migration.description,
                    style(format!("({elapsed:?})")).dim()
                );
            }
        }
    }

    // Close the connection before exiting:
    // * For MySQL and Postgres this should ensure timely cleanup on the server side,
    //   including decrementing the open connection count.
    // * For SQLite this should checkpoint and delete the WAL file to ensure the migrations
    //   were actually applied to the database file and aren't just sitting in the WAL file.
    let _ = conn.close().await;

    Ok(())
}

pub async fn revert(
    config: &Config,
    migration_source: &MigrationSourceOpt,
    connect_opts: &ConnectOpts,
    dry_run: bool,
    ignore_missing: bool,
    target_version: Option<i64>,
) -> anyhow::Result<()> {
    let migrator = migration_source.resolve(config).await?;

    // never revert below a rollup's baseline; 0 or less means down to it
    let floor = migrator.baseline()?.map_or(i64::MIN, |b| b.threshold());
    if let Some(target_version) = target_version {
        if target_version > 0 && target_version < floor {
            bail!(MigrateError::RevertPastRollup(target_version));
        }
        if target_version != 0 && !migrator.version_exists(target_version) {
            bail!(MigrateError::VersionNotPresent(target_version));
        }
    }

    let mut conn = crate::connect(config, connect_opts).await?;

    // FIXME: we should not be creating anything here if it doesn't exist
    for schema_name in &config.migrate.create_schemas {
        conn.create_schema_if_not_exists(schema_name).await?;
    }

    conn.ensure_migrations_table(config.migrate.table_name())
        .await?;

    let version = conn.dirty_version(config.migrate.table_name()).await?;
    if let Some(version) = version {
        bail!(MigrateError::Dirty(version));
    }

    let applied_migrations = conn
        .list_applied_migrations(config.migrate.table_name())
        .await?;
    validate_applied_migrations(&applied_migrations, &migrator, ignore_missing)?;

    let latest_version = applied_migrations
        .iter()
        .max_by(|x, y| x.version.cmp(&y.version))
        .map(|migration| migration.version)
        .unwrap_or(0);
    if let Some(target_version) = target_version {
        if target_version > latest_version {
            bail!(MigrateError::VersionTooNew(target_version, latest_version));
        }
    }

    let applied_migrations: HashMap<_, _> = applied_migrations
        .into_iter()
        .map(|m| (m.version, m))
        .collect();

    let mut is_applied = false;
    for migration in migrator.iter().rev() {
        if !migration.migration_type.is_down_migration() || migration.version <= floor {
            // Skipping non down migration
            // This will skip any simple or up migration file
            continue;
        }

        if applied_migrations.contains_key(&migration.version) {
            let skip =
                target_version.is_some_and(|target_version| migration.version <= target_version);

            let elapsed = if dry_run || skip {
                Duration::new(0, 0)
            } else {
                conn.revert(config.migrate.table_name(), migration).await?
            };
            let text = if skip {
                "Skipped"
            } else if dry_run {
                "Can apply"
            } else {
                "Applied"
            };

            println!(
                "{} {}/{} {} {}",
                text,
                style(migration.version).cyan(),
                style(migration.migration_type.label()).green(),
                migration.description,
                style(format!("({elapsed:?})")).dim()
            );

            is_applied = true;

            // Only a single migration will be reverted at a time if no target
            // version is supplied, so we break.
            if target_version.is_none() {
                break;
            }
        }
    }
    if !is_applied {
        println!("No migrations available to revert");
    }

    let _ = conn.close().await;

    Ok(())
}

pub async fn rollup(
    config: &Config,
    migration_source: &MigrationSourceOpt,
    connect_opts: &ConnectOpts,
    through: Option<i64>,
    start: i64,
) -> anyhow::Result<()> {
    let dir = Path::new(migration_source.resolve_path(config));
    let old_dir = dir.join(".old");
    let url = connect_opts.expect_db_url()?;

    // the dump of `.old/` written as the baseline is the one the check compares against
    let mut old_dump = None;
    if let Some(through) = through {
        anyhow::ensure!(
            !old_dir.exists(),
            "{} already exists: delete it once every database has converted, then roll up again",
            old_dir.display()
        );
        let migrator = migration_source.resolve(config).await?;
        let old: Vec<Migration> = migrator
            .iter()
            .filter(|m| m.version <= through)
            .cloned()
            .collect();
        anyhow::ensure!(!old.is_empty(), "no migrations at or below {through}");
        if let Some(next) = migrator.iter().find(|m| m.version > through) {
            anyhow::ensure!(
                start + 2 < next.version,
                "the baseline versions {start} to {} must sort before migration {}",
                start + 2,
                next.version
            );
        }

        let dump = old_dump.insert(scratch_dump(config, url, "a", old).await?);

        fs::create_dir(&old_dir)?;
        for (migration, path) in
            sqlx::migrate::resolve_blocking_with_config(dir, &config.migrate.to_resolve_config())?
        {
            if migration.version <= through {
                fs::rename(
                    &path,
                    old_dir.join(path.file_name().context("no file name")?),
                )?;
            }
        }
        let parts = [
            ("schema", &dump.schema),
            ("seed", &dump.data),
            ("constraints", &dump.post_data),
        ];
        for (version, (name, sql)) in (start..).zip(parts) {
            let path = dir.join(format!("{version}_{name}.sql"));
            println!("Creating {}", style(path.display()).cyan());
            fs::write(
                path,
                format!("-- Generated by `sqlx migrate rollup`.\n{sql}"),
            )?;
        }
        let baseline = Baseline {
            files: (start..start + 3).map(|v| (v, None)).collect(),
            ..Baseline::default()
        };
        fs::write(old_dir.join("BASELINE"), baseline.to_string())?;
    }

    let migrator = migration_source.resolve(config).await?;
    let mut baseline = migrator.baseline()?.with_context(|| {
        format!(
            "no rollup: {} not found",
            old_dir.join("BASELINE").display()
        )
    })?;
    let files: Vec<Migration> = migrator
        .iter()
        .filter(|m| baseline.files.iter().any(|f| f.0 == m.version))
        .cloned()
        .collect();

    let old = match old_dump {
        Some(dump) => dump,
        None => scratch_dump(config, url, "a", migrator.old_migrations.to_vec()).await?,
    };
    let new = scratch_dump(config, url, "b", files.clone()).await?;
    let diff = dump_diff(&old, &new, &baseline.accept);
    if !diff.is_empty() {
        for line in &diff {
            println!("{line}");
        }
        bail!(
            "the baseline does not build the same database as .old/ \
             (- only in .old/, + only in the baseline); fix the baseline files, \
             or add an `accept <text>` line to BASELINE for a difference that is only printing"
        );
    }

    for (version, checksum) in &mut baseline.files {
        *checksum = files
            .iter()
            .find(|m| m.version == *version)
            .map(|m| m.checksum.to_vec());
    }
    fs::write(old_dir.join("BASELINE"), baseline.to_string())?;
    println!("The baseline builds the same database as .old/; checksums written to BASELINE");

    Ok(())
}

/// Build a scratch database from `migrations`, dump it, and drop it.
async fn scratch_dump(
    config: &Config,
    url: &str,
    suffix: &str,
    migrations: Vec<Migration>,
) -> anyhow::Result<Dump> {
    // `<url>_rollup_<suffix>`, keeping any query string
    let (base, query) = url.split_once('?').map_or((url, ""), |(b, q)| (b, q));
    let url = format!(
        "{base}_rollup_{suffix}{}{query}",
        if query.is_empty() { "" } else { "?" }
    );
    let table_name = config.migrate.table_name();

    if Any::database_exists(&url).await? {
        Any::drop_database(&url).await?;
    }
    Any::create_database(&url).await?;
    let dump = async {
        let mut migrator = Migrator::with_migrations(migrations);
        migrator.dangerous_set_table_name(table_name.to_owned());
        for schema in &config.migrate.create_schemas {
            migrator.create_schema(schema.to_string());
        }
        let mut conn = AnyConnection::connect_with_driver_config(&url, &config.drivers).await?;
        migrator.run_direct(None, &mut conn, false).await?;
        conn.close().await?;
        anyhow::Ok(Any::dump_database(&url, table_name).await?)
    }
    .await;
    Any::drop_database(&url).await?;
    dump
}

/// Lines only in `old` (`-`) or only in `new` (`+`), skipping lines that contain an accepted text.
fn dump_diff(old: &Dump, new: &Dump, accept: &[String]) -> Vec<String> {
    let mut counts = BTreeMap::<&str, i64>::new();
    for (dump, n) in [(old, 1), (new, -1)] {
        for line in [&dump.schema, &dump.data, &dump.post_data]
            .iter()
            .flat_map(|s| s.lines())
        {
            *counts.entry(line.trim()).or_default() += n;
        }
    }
    counts
        .into_iter()
        .filter(|(line, n)| {
            *n != 0 && !line.is_empty() && !accept.iter().any(|a| line.contains(a.as_str()))
        })
        .map(|(line, n)| format!("{} {line}", if n > 0 { "-" } else { "+" }))
        .collect()
}

pub fn build_script(
    config: &Config,
    migration_source: &MigrationSourceOpt,
    force: bool,
) -> anyhow::Result<()> {
    let source = migration_source.resolve_path(config);

    anyhow::ensure!(
        Path::new("Cargo.toml").exists(),
        "must be run in a Cargo project root"
    );

    anyhow::ensure!(
        (force || !Path::new("build.rs").exists()),
        "build.rs already exists; use --force to overwrite"
    );

    let contents = format!(
        r#"// generated by `sqlx migrate build-script`
fn main() {{
    // trigger recompilation when a new migration is added
    println!("cargo:rerun-if-changed={source}");
}}
"#,
    );

    fs::write("build.rs", contents)?;

    println!("Created `build.rs`; be sure to check it into version control!");

    Ok(())
}
