//! R22 (X1): `database-identity` — which database the service would open.
//!
//! The configuration, `DATABASE_URL` and `--db-path` are resolved exactly as
//! for every other command (`resolve_storage_url`), and the database is opened
//! read-only: no migration, no config version, no write, never a new SQLite
//! file, and no check of the migration state, so any schema version works.
//! Pretty output is one ASCII line, the token, which the runbooks compare
//! with what the operator's own client sees.

use std::io::{self, Write};

use rss_ai_news_config as config;
use rss_ai_news_storage::{OpenedDatabase, StoragePool, opened_database};
use serde::Serialize;

use crate::{args::Cli, db_url::resolve_storage_url, error::CliError, output::CommandSummary};

#[derive(Debug, Clone, Serialize)]
pub struct DatabaseIdentitySummary {
    /// `sqlite|<st_dev>|<st_ino>|<encoding>`, or the value of
    /// [`rss_ai_news_storage::POSTGRES_IDENTITY_SQL`].
    pub token: String,
    pub driver: &'static str,
    #[serde(flatten)]
    pub detail: IdentityDetail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum IdentityDetail {
    Sqlite {
        path: String,
        dev: u64,
        ino: u64,
        encoding: String,
    },
    Postgres {
        database: String,
        oid: u32,
        postmaster_start_epoch: String,
    },
}

impl CommandSummary for DatabaseIdentitySummary {
    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        writeln!(writer, "{}", self.token)
    }
}

pub async fn run(cli: &Cli) -> Result<DatabaseIdentitySummary, CliError> {
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let url = resolve_storage_url(&loaded)?;
    let pool = StoragePool::build_read_only(
        &url,
        u32::try_from(loaded.app.database.busy_timeout_ms).unwrap_or(u32::MAX),
    )
    .await?;
    match opened_database(&pool).await? {
        OpenedDatabase::Sqlite { file, encoding } => sqlite_identity(&file, encoding),
        OpenedDatabase::Postgres { token } => postgres_identity(token),
    }
}

fn refused(reason: String) -> CliError {
    CliError::DatabaseIdentityRefused { reason }
}

/// `sqlite|<st_dev>|<st_ino>|<encoding>` for the `main` file SQLite reports
/// (`std::fs::metadata`, so the numbers equal GNU `stat -c '%d'` / `'%i'`).
/// Refused for an in-memory database, for a file that is not a regular one,
/// and (R23, DB2) for a file with more than one name: SQLite's `-wal` and
/// `-shm` follow the name it opened, so another name of the same inode can
/// miss committed rows.
fn sqlite_identity(file: &str, encoding: String) -> Result<DatabaseIdentitySummary, CliError> {
    if file.is_empty() {
        return Err(refused(
            "the SQLite database has no file (in memory); there is no file to identify".to_string(),
        ));
    }
    let metadata = std::fs::metadata(file).map_err(|error| {
        refused(format!(
            "cannot read the metadata of the SQLite database {file:?}: {error}"
        ))
    })?;
    if !metadata.is_file() {
        return Err(refused(format!(
            "the SQLite database {file:?} is not a regular file"
        )));
    }
    let (dev, ino, names) = file_id(&metadata)?;
    if names != 1 {
        return Err(refused(format!(
            "the SQLite database {file:?} has {names} names (hard links); SQLite's -wal and -shm \
             follow the name it is opened by, so it cannot be identified by its inode"
        )));
    }
    Ok(DatabaseIdentitySummary {
        token: format!("sqlite|{dev}|{ino}|{encoding}"),
        driver: "sqlite",
        detail: IdentityDetail::Sqlite {
            path: file.to_string(),
            dev,
            ino,
            encoding,
        },
    })
}

/// `(st_dev, st_ino, st_nlink)`.
#[cfg(unix)]
fn file_id(metadata: &std::fs::Metadata) -> Result<(u64, u64, u64), CliError> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino(), metadata.nlink()))
}

#[cfg(not(unix))]
fn file_id(_metadata: &std::fs::Metadata) -> Result<(u64, u64, u64), CliError> {
    Err(refused(
        "a SQLite file's st_dev and st_ino exist on Unix only".to_string(),
    ))
}

/// The PostgreSQL token as the server printed it, and its fields for JSON.
fn postgres_identity(token: String) -> Result<DatabaseIdentitySummary, CliError> {
    let detail = parse_postgres_token(&token).ok_or_else(|| {
        refused(format!(
            "unexpected identity value from PostgreSQL: {token:?}"
        ))
    })?;
    Ok(DatabaseIdentitySummary {
        token,
        driver: "postgres",
        detail,
    })
}

/// `postgres|<hex of the UTF-8 name>|<oid>|<epoch>`; `None` for anything
/// else, so a token that is not one ASCII line is never printed.
fn parse_postgres_token(token: &str) -> Option<IdentityDetail> {
    let mut parts = token.split('|');
    let (Some("postgres"), Some(name), Some(oid), Some(epoch), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    let epoch_is_a_number = !epoch.is_empty()
        && epoch
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.');
    if !epoch_is_a_number {
        return None;
    }
    let name = hex::decode(name).ok()?;
    Some(IdentityDetail::Postgres {
        database: String::from_utf8_lossy(&name).into_owned(),
        oid: oid.parse().ok()?,
        postmaster_start_epoch: epoch.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R22 (X1): the PostgreSQL token is split into its fields; anything that
    /// is not exactly `postgres|<hex>|<oid>|<digits and dots>` is refused.
    #[test]
    fn a_postgres_token_is_parsed_or_refused() {
        assert_eq!(
            parse_postgres_token("postgres|6e657773|16384|1764720000.123456"),
            Some(IdentityDetail::Postgres {
                database: "news".to_string(),
                oid: 16384,
                postmaster_start_epoch: "1764720000.123456".to_string(),
            })
        );
        for token in [
            "postgres|6e657773|16384",
            "postgres|6e657773|16384|1764720000.1|x",
            "sqlite|6e657773|16384|1764720000.1",
            "postgres|6e65777|16384|1764720000.1",
            "postgres|6e657773|-1|1764720000.1",
            "postgres|6e657773|16384|",
            "postgres|6e657773|16384|1764720000.1\n",
        ] {
            assert_eq!(parse_postgres_token(token), None, "{token:?}");
        }
    }
}
