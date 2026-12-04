//! R22 (X1): `rss-ai-news database-identity` names the database the service
//! would open, opened read-only, as one ASCII token.
#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
};

use clap::Parser;
use rss_ai_news_cli::{
    args::Cli,
    commands::{
        check_invocation,
        database_identity::{self, IdentityDetail},
    },
    exit_code::ExitCode,
    output::CommandSummary,
};
use rss_ai_news_storage::{
    StoragePool, applied_migration_versions, build_sqlite_pool, pending_migration_versions,
    run_migrations,
};
use sha2::{Digest, Sha256};
use sqlx::{Connection, sqlite::SqliteConnectOptions};
use tempfile::TempDir;

const CHILD_MARKER: &str = "RSS_AI_NEWS_IDENTITY_TEST_CHILD";
const CHILD_ROOT: &str = "RSS_AI_NEWS_IDENTITY_TEST_ROOT";
const CHILD_EXPECT: &str = "RSS_AI_NEWS_IDENTITY_TEST_EXPECT";

/// `configs/app.toml.example` with `sqlite_path` set, and `report_tail`
/// appended to the multi-line `report_template` after `{items}`.
fn write_config(root: &Path, sqlite_path: &str, report_tail: &str) {
    fs::create_dir_all(root.join("categories")).expect("create config dir");
    let example = include_str!("../../../configs/app.toml.example");
    assert_eq!(example.matches("{items}\n\"\"\"").count(), 1);
    let app = example.replace("data/rss-ai-news.db", sqlite_path).replace(
        "{items}\n\"\"\"",
        &format!("{{items}}\n{report_tail}\"\"\""),
    );
    fs::write(root.join("app.toml"), app).expect("write app.toml");
    fs::write(
        root.join("categories/ai.toml"),
        r#"
schema_version = "1"

[category]
key = "ai"
display_name = "AI"
priority = 10

[[sources]]
key = "fixture-source"
display_name = "Fixture Source"
feed_url = "https://example.test/feed.xml"
feed_kind = "rss"
priority = 10
enabled = true
"#,
    )
    .expect("write category");
}

async fn migrated(path: &Path) {
    let pool = build_sqlite_pool(path, 1, 5_000).await.expect("pool");
    let storage = StoragePool::Sqlite(pool.clone());
    run_migrations(&storage).await.expect("migrate");
    pool.close().await;
}

fn identity_cli(config_dir: &Path) -> Cli {
    Cli::try_parse_from([
        "rss-ai-news",
        "--config-dir",
        config_dir.to_str().unwrap(),
        "database-identity",
    ])
    .expect("parse")
}

fn sqlite_token(path: &Path, encoding: &str) -> String {
    let metadata = fs::metadata(path).expect("metadata");
    format!("sqlite|{}|{}|{encoding}", metadata.dev(), metadata.ino())
}

/// R22 (X1): the token is `sqlite|<st_dev>|<st_ino>|UTF-8` of the configured
/// file; pretty output is that one ASCII line; JSON carries the driver, the
/// path SQLite reports (the same file), `dev`, `ino` and the encoding.
#[tokio::test]
async fn the_sqlite_token_is_the_configured_files_identity() {
    let temp = TempDir::new().expect("temp dir");
    let db = temp.path().join("real.db");
    migrated(&db).await;
    write_config(temp.path(), db.to_str().unwrap(), "");

    let summary = database_identity::run(&identity_cli(temp.path()))
        .await
        .expect("database-identity runs");

    let token = sqlite_token(&db, "UTF-8");
    assert_eq!(summary.token, token);
    let mut pretty = Vec::new();
    summary.render_pretty(&mut pretty).unwrap();
    assert_eq!(String::from_utf8(pretty).unwrap(), format!("{token}\n"));
    assert!(token.is_ascii());
    let json = serde_json::to_value(&summary).unwrap();
    assert_eq!(json["driver"], "sqlite");
    assert_eq!(json["token"], token.as_str());
    assert_eq!(json["encoding"], "UTF-8");
    let metadata = fs::metadata(&db).unwrap();
    assert_eq!(json["dev"], metadata.dev());
    assert_eq!(json["ino"], metadata.ino());
    let IdentityDetail::Sqlite { path, .. } = &summary.detail else {
        panic!("{summary:?}")
    };
    assert_eq!(
        fs::canonicalize(path).unwrap(),
        fs::canonicalize(&db).unwrap()
    );
}

/// R22 (X1, AA1): a valid configuration whose multi-line `report_template`
/// holds a `[database]` line and `sqlite_path = "<archive>"`, both files
/// present. TOML's `sqlite_path` is the real file, and that is the one named.
#[tokio::test]
async fn a_database_section_inside_a_template_does_not_move_the_identity() {
    let temp = TempDir::new().expect("temp dir");
    let db = temp.path().join("real.db");
    let archive = temp.path().join("archive.db");
    migrated(&db).await;
    migrated(&archive).await;
    write_config(
        temp.path(),
        db.to_str().unwrap(),
        &format!("[database]\nsqlite_path = \"{}\"\n", archive.display()),
    );
    let app = fs::read_to_string(temp.path().join("app.toml")).unwrap();
    assert!(app.contains(&format!(
        "[database]\nsqlite_path = \"{}\"",
        archive.display()
    )));

    let summary = database_identity::run(&identity_cli(temp.path()))
        .await
        .expect("database-identity runs");

    assert_eq!(summary.token, sqlite_token(&db, "UTF-8"));
    assert_ne!(summary.token, sqlite_token(&archive, "UTF-8"));
}

/// R22 (X1): a configured file that does not exist is refused and not
/// created (nor its `-wal` / `-shm`).
#[tokio::test]
async fn a_missing_database_is_refused_and_not_created() {
    let temp = TempDir::new().expect("temp dir");
    let db = temp.path().join("missing.db");
    write_config(temp.path(), db.to_str().unwrap(), "");

    let error = database_identity::run(&identity_cli(temp.path()))
        .await
        .expect_err("refused");

    assert_eq!(error.exit_code(), ExitCode::RuntimeError, "{error}");
    let created: Vec<_> = fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("missing.db"))
        .collect();
    assert!(created.is_empty(), "{created:?}");
}

/// R22 (X1): an in-memory database has no file, and `/dev/null` is not a
/// regular file: both refused (exit 1, kind `database_identity_refused`).
#[tokio::test]
async fn a_database_without_a_regular_file_is_refused() {
    for (sqlite_path, message) in [
        (
            ":memory:",
            "database-identity: the SQLite database has no file (in memory); there is no file to \
             identify"
                .to_string(),
        ),
        (
            "/dev/null",
            "database-identity: the SQLite database \"/dev/null\" is not a regular file"
                .to_string(),
        ),
    ] {
        let temp = TempDir::new().expect("temp dir");
        write_config(temp.path(), sqlite_path, "");

        let error = database_identity::run(&identity_cli(temp.path()))
            .await
            .expect_err("refused");

        assert_eq!(
            (error.error_kind(), error.exit_code()),
            ("database_identity_refused", ExitCode::RuntimeError)
        );
        assert_eq!(error.display_user(), message);
    }
}

/// R23 (DB2, AC1): a database file with a second name (a hard link) is
/// refused (exit 1, `database_identity_refused`, the message as specified):
/// SQLite's `-wal` and `-shm` follow the name it opened, so the inode does
/// not identify what a client of the other name sees. The database is in
/// rollback-journal mode, so nothing at all is created. Once the second name
/// is gone the same file reports its token.
#[tokio::test]
async fn a_hard_linked_database_is_refused_until_it_has_one_name() {
    let temp = TempDir::new().expect("temp dir");
    let db = temp.path().join("live.db");
    let options = SqliteConnectOptions::new()
        .filename(&db)
        .create_if_missing(true);
    let mut connection = sqlx::SqliteConnection::connect_with(&options)
        .await
        .expect("create");
    sqlx::query("CREATE TABLE t (x TEXT)")
        .execute(&mut connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
    let other = temp.path().join("rss-ai-news.db");
    fs::hard_link(&db, &other).unwrap();
    write_config(temp.path(), db.to_str().unwrap(), "");
    let listing = || {
        let mut names: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = listing();

    let error = database_identity::run(&identity_cli(temp.path()))
        .await
        .expect_err("refused");

    assert_eq!(
        (error.error_kind(), error.exit_code()),
        ("database_identity_refused", ExitCode::RuntimeError)
    );
    let message = error.display_user();
    let expected = |path: &Path| {
        format!(
            "database-identity: the SQLite database {:?} has 2 names (hard links); SQLite's -wal \
             and -shm follow the name it is opened by, so it cannot be identified by its inode",
            path.to_str().unwrap()
        )
    };
    let canonical = fs::canonicalize(&db).unwrap();
    assert!(
        message == expected(&db) || message == expected(&canonical),
        "{message}"
    );
    assert_eq!(listing(), before, "nothing created");

    fs::remove_file(&other).unwrap();
    let summary = database_identity::run(&identity_cli(temp.path()))
        .await
        .expect("one name: reported");
    assert_eq!(summary.token, sqlite_token(&db, "UTF-8"));
}

/// R22 (X1): a database with pending migrations (an older schema) is
/// reported; its migration history and its file are byte-for-byte unchanged.
#[tokio::test]
async fn an_older_schema_is_reported_and_left_unchanged() {
    let temp = TempDir::new().expect("temp dir");
    let db = temp.path().join("old.db");
    migrated(&db).await;
    let pool = build_sqlite_pool(&db, 1, 5_000).await.expect("pool");
    sqlx::query(
        "DELETE FROM _sqlx_migrations WHERE version >= (SELECT MAX(version) - 1 FROM _sqlx_migrations)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let storage = StoragePool::Sqlite(pool.clone());
    let applied = applied_migration_versions(&storage).await.unwrap();
    assert!(!pending_migration_versions(&storage, &applied).is_empty());
    pool.close().await;
    write_config(temp.path(), db.to_str().unwrap(), "");
    let bytes = Sha256::digest(fs::read(&db).unwrap());

    let summary = database_identity::run(&identity_cli(temp.path()))
        .await
        .expect("database-identity runs");

    assert_eq!(summary.token, sqlite_token(&db, "UTF-8"));
    assert_eq!(
        Sha256::digest(fs::read(&db).unwrap()),
        bytes,
        "file unchanged"
    );
    let pool = build_sqlite_pool(&db, 1, 5_000).await.expect("pool");
    let storage = StoragePool::Sqlite(pool.clone());
    assert_eq!(applied_migration_versions(&storage).await.unwrap(), applied);
    pool.close().await;
}

/// R22 (X1): a UTF-16 database reports its encoding as SQLite names it, so
/// its token never equals a `…|UTF-8` one.
#[tokio::test]
async fn a_utf16_database_reports_its_encoding() {
    let temp = TempDir::new().expect("temp dir");
    let db = temp.path().join("utf16.db");
    let options = SqliteConnectOptions::new()
        .filename(&db)
        .create_if_missing(true)
        .pragma("encoding", "'UTF-16le'");
    let mut connection = sqlx::SqliteConnection::connect_with(&options)
        .await
        .expect("create");
    sqlx::query("CREATE TABLE t (x TEXT)")
        .execute(&mut connection)
        .await
        .unwrap();
    connection.close().await.unwrap();
    write_config(temp.path(), db.to_str().unwrap(), "");

    let summary = database_identity::run(&identity_cli(temp.path()))
        .await
        .expect("database-identity runs");

    assert_eq!(summary.token, sqlite_token(&db, "UTF-16le"));
}

/// R22 (X1): read-only, so `--dry-run` is accepted.
#[test]
fn database_identity_accepts_dry_run() {
    let cli = Cli::try_parse_from(["rss-ai-news", "--dry-run", "database-identity"]).unwrap();
    assert!(cli.command.accepts_dry_run());
    assert!(check_invocation(&cli).is_ok());
}

/// In the parent: runs `test` in a child process whose environment holds
/// `DATABASE_URL` only as `database_url` gives it (`None`: unset), with a
/// working directory without `.env`, and the paths in `CHILD_ROOT` /
/// `CHILD_EXPECT`; asserts that one test passed there and returns `false`.
/// In the child: returns `true` (run the body).
fn run_in_child(test: &str, database_url: Option<&str>, root: &Path, expect: &Path) -> bool {
    if std::env::var_os(CHILD_MARKER).is_some() {
        return true;
    }
    let cwd = TempDir::new().expect("child cwd");
    let mut child = Process::new(std::env::current_exe().expect("test executable"));
    child
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD_MARKER, "1")
        .env(CHILD_ROOT, root)
        .env(CHILD_EXPECT, expect)
        .env_remove("DATABASE_URL")
        .current_dir(cwd.path())
        .stdin(Stdio::null());
    if let Some(url) = database_url {
        child.env("DATABASE_URL", url);
    }
    let output = child.output().expect("spawn child test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child test {test} failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    false
}

/// The child half: the token of the configuration at `CHILD_ROOT` is the
/// identity of the file at `CHILD_EXPECT`.
async fn child_token_names_the_expected_file() {
    let root = PathBuf::from(std::env::var_os(CHILD_ROOT).expect("root"));
    let expect = PathBuf::from(std::env::var_os(CHILD_EXPECT).expect("expect"));
    let summary = database_identity::run(&identity_cli(&root))
        .await
        .expect("database-identity runs");
    assert_eq!(summary.token, sqlite_token(&expect, "UTF-8"));
}

/// Two migrated files: `sqlite_path` names `configured.db`, the other one is
/// `other.db`.
async fn two_databases() -> (TempDir, PathBuf, PathBuf) {
    let temp = TempDir::new().expect("temp dir");
    let configured = temp.path().join("configured.db");
    let other = temp.path().join("other.db");
    migrated(&configured).await;
    migrated(&other).await;
    write_config(temp.path(), configured.to_str().unwrap(), "");
    (temp, configured, other)
}

/// R22 (X1): a non-empty `DATABASE_URL` wins over `sqlite_path`, as it does
/// for the service.
#[tokio::test]
async fn a_non_empty_database_url_wins_over_sqlite_path() {
    if std::env::var_os(CHILD_MARKER).is_some() {
        return child_token_names_the_expected_file().await;
    }
    let (temp, _configured, other) = two_databases().await;
    let url = format!("sqlite://{}", other.display());
    run_in_child(
        "a_non_empty_database_url_wins_over_sqlite_path",
        Some(&url),
        temp.path(),
        &other,
    );
}

/// R22 (X1): `DATABASE_URL` set in the environment but empty is no URL:
/// `sqlite_path` applies.
#[tokio::test]
async fn an_empty_database_url_falls_back_to_sqlite_path() {
    if std::env::var_os(CHILD_MARKER).is_some() {
        return child_token_names_the_expected_file().await;
    }
    let (temp, configured, _other) = two_databases().await;
    run_in_child(
        "an_empty_database_url_falls_back_to_sqlite_path",
        Some(""),
        temp.path(),
        &configured,
    );
}
