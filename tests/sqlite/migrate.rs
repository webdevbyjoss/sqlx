use sqlx::migrate::{Migrate, MigrateError, Migrator};
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{Sqlite, SqliteConnection};
use sqlx::Executor;
use sqlx::Row;
use std::path::Path;

#[sqlx::test(migrations = false)]
async fn simple(mut conn: PoolConnection<Sqlite>) -> anyhow::Result<()> {
    clean_up(&mut conn).await?;

    let migrator = Migrator::new(Path::new("tests/sqlite/migrations_simple")).await?;

    // run migration
    migrator.run(&mut conn).await?;

    // check outcome
    let res: String = conn
        .fetch_one("SELECT some_payload FROM migrations_simple_test")
        .await?
        .get(0);
    assert_eq!(res, "110_suffix");

    // running it a 2nd time should still work
    migrator.run(&mut conn).await?;

    Ok(())
}

#[sqlx::test(migrations = false)]
async fn reversible(mut conn: PoolConnection<Sqlite>) -> anyhow::Result<()> {
    clean_up(&mut conn).await?;

    let migrator = Migrator::new(Path::new("tests/sqlite/migrations_reversible")).await?;

    // run migration
    migrator.run(&mut conn).await?;

    // check outcome
    let res: i64 = conn
        .fetch_one("SELECT some_payload FROM migrations_reversible_test")
        .await?
        .get(0);
    assert_eq!(res, 101);

    // roll back nothing (last version)
    migrator.undo(&mut conn, 20220721125033).await?;

    // check outcome
    let res: i64 = conn
        .fetch_one("SELECT some_payload FROM migrations_reversible_test")
        .await?
        .get(0);
    assert_eq!(res, 101);

    // roll back one version
    migrator.undo(&mut conn, 20220721124650).await?;

    // check outcome
    let res: i64 = conn
        .fetch_one("SELECT some_payload FROM migrations_reversible_test")
        .await?
        .get(0);
    assert_eq!(res, 100);

    Ok(())
}

#[sqlx::test(migrations = false)]
async fn skip(mut conn: PoolConnection<Sqlite>) -> anyhow::Result<()> {
    clean_up(&mut conn).await?;
    let migrator = Migrator::new(Path::new("tests/sqlite/migrations_reversible")).await?;

    // get to the state of after the first migration manually
    let sql = include_str!("migrations_reversible/20220721124650_add_table.up.sql");
    let statements: Vec<&str> = sql.split(';').filter(|s| !s.trim().is_empty()).collect();
    for statement in statements {
        conn.execute(statement).await?;
    }

    // skip first migration
    migrator.skip(&mut conn, Some(20220721124650)).await?;

    // check outcome
    let res: i64 = conn
        .fetch_one("SELECT some_payload FROM migrations_reversible_test")
        .await?
        .get(0);
    assert_eq!(res, 100);

    // run remaining migration
    migrator.run(&mut conn).await?;

    // check outcome
    let res: i64 = conn
        .fetch_one("SELECT some_payload FROM migrations_reversible_test")
        .await?
        .get(0);
    assert_eq!(res, 101);

    // roll back one version
    migrator.undo(&mut conn, 20220721124650).await?;

    // check outcome
    let res: i64 = conn
        .fetch_one("SELECT some_payload FROM migrations_reversible_test")
        .await?
        .get(0);
    assert_eq!(res, 100);

    Ok(())
}

#[sqlx::test(migrations = false)]
async fn no_tx(mut conn: PoolConnection<Sqlite>) -> anyhow::Result<()> {
    clean_up(&mut conn).await?;
    let migrator = Migrator::new(Path::new("tests/sqlite/migrations_no_tx")).await?;

    // run migration
    migrator.run(&mut conn).await?;

    Ok(())
}

#[sqlx::test(migrations = false)]
async fn no_tx_reversible(mut conn: PoolConnection<Sqlite>) -> anyhow::Result<()> {
    clean_up(&mut conn).await?;

    let migrator = Migrator::new(Path::new("tests/sqlite/migrations_no_tx_reversible")).await?;

    // run migration
    migrator.run(&mut conn).await?;

    // check outcome
    let res: String = conn.fetch_one("PRAGMA JOURNAL_MODE").await?.get(0);
    assert_eq!(res, "wal".to_string());

    // roll back
    migrator.undo(&mut conn, -1).await?;

    // check outcome
    let res: String = conn.fetch_one("PRAGMA JOURNAL_MODE").await?.get(0);
    assert_eq!(res, "delete".to_string());

    Ok(())
}

const ROLLUP: &str = "tests/sqlite/migrations_rollup";

async fn versions(conn: &mut SqliteConnection) -> anyhow::Result<Vec<i64>> {
    Ok(
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(conn)
            .await?,
    )
}

#[sqlx::test(migrations = false)]
async fn rollup_fresh(mut conn: PoolConnection<Sqlite>) -> anyhow::Result<()> {
    // `migrate!()` embeds `.old/` and BASELINE, and checks them at compile time
    let migrator = sqlx::migrate!("tests/sqlite/migrations_rollup");
    assert_eq!(migrator.old_migrations.len(), 2);
    migrator.run(&mut conn).await?;
    assert_eq!(versions(&mut conn).await?, [1, 2, 3, 20]);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn rollup_converts(mut conn: PoolConnection<Sqlite>) -> anyhow::Result<()> {
    // a database on the old history, one migration behind
    let old = Migrator::new(Path::new("tests/sqlite/migrations_rollup/.old")).await?;
    old.run_to(10, &mut conn).await?;

    let mut migrator = Migrator::new(Path::new(ROLLUP)).await?;
    let baseline = migrator.baseline.clone().unwrap();

    // `convert false` catches up on the old set and skips the baseline
    let old_set = migrator.old_migrations.to_vec();
    migrator.set_rollup(old_set, baseline.replace("convert true", "convert false"));
    migrator.run(&mut conn).await?;
    assert_eq!(versions(&mut conn).await?, [10, 11, 20]);

    // `convert true` swaps the old rows for the baseline rows and runs nothing again
    Migrator::new(Path::new(ROLLUP))
        .await?
        .run(&mut conn)
        .await?;
    assert_eq!(versions(&mut conn).await?, [1, 2, 3, 20]);
    let users: i64 = conn
        .fetch_one("SELECT count(*) FROM rollup_users")
        .await?
        .get(0);
    assert_eq!(users, 1);

    // converting again finds no old rows, as when another process converted first
    assert!(
        !conn
            .convert_rollup("_sqlx_migrations", &[10, 11], &[])
            .await?
    );
    assert_eq!(versions(&mut conn).await?, [1, 2, 3, 20]);

    // never below the baseline
    let err = migrator.undo(&mut conn, 2).await.unwrap_err();
    assert!(matches!(err, MigrateError::RevertPastRollup(2)), "{err}");
    Ok(())
}

/// Ensure that we have a clean initial state.
async fn clean_up(conn: &mut SqliteConnection) -> anyhow::Result<()> {
    conn.execute("DROP TABLE migrations_simple_test").await.ok();
    conn.execute("DROP TABLE migrations_reversible_test")
        .await
        .ok();
    conn.execute("DROP TABLE _sqlx_migrations").await.ok();

    Ok(())
}
