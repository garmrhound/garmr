//! Postgres store: connection setup and migrations.
//!
//! Needs the compose Postgres (`docker compose up -d postgres`). `DATABASE_URL`
//! comes from `.cargo/config.toml` unless set in the environment.

use std::time::Duration;

use garmr::store::{PgStore, PoolSettings, StoreInitError};
use sqlx::PgPool;

const PASSWORD: &str = "hunter2-do-not-echo";
/// How long a connect to a server that refuses connections keeps trying:
/// sqlx retries until the pool's acquire timeout (5 s by default).
const GIVE_UP_AFTER: Duration = Duration::from_millis(250);

fn database_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL must be set; see CLAUDE.md")
}

#[tokio::test]
async fn connect_rejects_a_malformed_url_without_echoing_it() {
    // Arrange
    let url = format!("postgres://garmr:{PASSWORD}@localhost:not-a-port/garmr");

    // Act
    let error = PgStore::connect(&url, PoolSettings::default())
        .await
        .expect_err("must fail");

    // Assert
    assert!(matches!(error, StoreInitError::InvalidUrl));
    assert!(!format!("{error:?} {error}").contains(PASSWORD));
}

#[tokio::test]
async fn connect_reports_an_unreachable_server_without_echoing_the_password() {
    // Arrange: port 1 on loopback refuses connections.
    let url = format!("postgres://garmr:{PASSWORD}@127.0.0.1:1/garmr");
    let settings = PoolSettings {
        acquire_timeout: GIVE_UP_AFTER,
        ..PoolSettings::default()
    };

    // Act
    let error = PgStore::connect(&url, settings)
        .await
        .expect_err("must fail");

    // Assert
    assert!(matches!(error, StoreInitError::Connect(_)));
    let debug = format!("{error:?}");
    let rendered = format!("{debug} {:#}", anyhow::Error::from(error));
    assert!(!rendered.contains(PASSWORD));
}

#[tokio::test]
async fn connect_opens_a_working_pool() {
    // Arrange
    let url = database_url();

    // Act
    let store = PgStore::connect(&url, PoolSettings::default())
        .await
        .expect("connect");
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(store.pool())
        .await
        .expect("query");

    // Assert
    assert_eq!(one, 1);
}

#[sqlx::test(migrations = false)]
async fn migrate_applies_every_migration_and_is_safe_to_rerun(pool: PgPool) {
    // Arrange
    let store = PgStore::from_pool(pool);

    // Act: a second run must be a no-op, as on every restart.
    store.migrate().await.expect("first run");
    store.migrate().await.expect("second run");

    // Assert: every embedded migration is recorded as applied.
    assert!(PgStore::migration_count() > 0, "no migrations embedded");
    let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE success")
        .fetch_one(store.pool())
        .await
        .expect("query");
    assert_eq!(applied, i64::try_from(PgStore::migration_count()).unwrap());
}

#[sqlx::test(migrations = false)]
async fn migrate_tolerates_a_newer_migration_from_another_replica(pool: PgPool) {
    // Arrange: during a rolling deploy a newer replica has already applied a
    // migration this binary doesn't know about.
    let store = PgStore::from_pool(pool);
    store.migrate().await.expect("first run");
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (99999999999999, 'from a newer release', true, '\\x00', 0)",
    )
    .execute(store.pool())
    .await
    .expect("insert");

    // Act: this (older) binary restarts.
    let result = store.migrate().await;

    // Assert
    assert!(
        result.is_ok(),
        "an older replica must still start: {result:?}"
    );
}

#[tokio::test]
async fn connect_reports_a_wrong_password_without_echoing_it() {
    // Arrange: the dev server, with the right user and a wrong password.
    let mut url = url::Url::parse(&database_url()).expect("DATABASE_URL");
    url.set_password(Some(PASSWORD)).expect("set password");

    // Act
    let error = PgStore::connect(url.as_str(), PoolSettings::default())
        .await
        .expect_err("must fail");

    // Assert
    assert!(matches!(error, StoreInitError::Connect(_)));
    let debug = format!("{error:?}");
    let rendered = format!("{debug} {:#}", anyhow::Error::from(error));
    assert!(!rendered.contains(PASSWORD));
}
