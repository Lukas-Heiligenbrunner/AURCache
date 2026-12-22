use crate::backup::{self, Backup};
use crate::helpers::collation::warn_on_stale_collations;
use crate::helpers::dbtype::database_type;
use crate::helpers::sqlstate;
use crate::migration::Migrator;
use anyhow::{anyhow, bail};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend};
use sea_orm_migration::MigratorTrait;
use std::fs;
use std::path::Path;
use std::time::Duration;
use tracing::log::LevelFilter;
use tracing::{debug, info, warn};

/// Read a required Postgres env var, with a message naming it.
fn required_env(var: aurcache_common::server_env::Var) -> anyhow::Result<String> {
    var.get().map_err(|_| anyhow!("No {var} envvar specified"))
}

/// Percent-encode a URL userinfo component (username or password), or the
/// database name, which the URL's path holds.
///
/// Only unreserved characters pass through: everything else — `@` and `:`
/// which structure the URL, `%` which starts an escape, `/`, `?`, `#`, and
/// any non-ASCII byte — becomes `%XX`. Over-encoding the sub-delims is
/// harmless in userinfo and keeps the allowlist to what cannot break.
fn encode_userinfo(s: &str) -> String {
    const UNRESERVED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        if UNRESERVED.contains(&byte) {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            write!(out, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    out
}

/// `s` with each `%XX` escape decoded, if it has one and the result is
/// UTF-8. A `%` that starts no escape stays as it is, as a URL parser leaves
/// it.
fn percent_decoded(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut has_escape = false;
    let mut at = 0;
    while at < bytes.len() {
        let escape = (bytes[at] == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escape {
            Some(byte) => {
                out.push(byte);
                has_escape = true;
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    if !has_escape {
        return None;
    }
    String::from_utf8(out).ok()
}

pub async fn init_db() -> anyhow::Result<DatabaseConnection> {
    let db = match database_type() {
        DbBackend::Sqlite => open_sqlite().await?,
        DbBackend::Postgres => open_postgres().await?,
        _ => bail!("Unsupported database type"),
    };
    Migrator::up(&db, None).await?;
    Ok(db)
}

/// Where the SQLite database is, relative to the working directory.
const SQLITE_DIR: &str = "db";

/// Open the SQLite database, copied aside first if a migration is pending.
async fn open_sqlite() -> anyhow::Result<DatabaseConnection> {
    fs::create_dir_all(SQLITE_DIR)?;

    let db_name = aurcache_common::server_env::DB_NAME
        .get()
        .unwrap_or_else(|_| "db.sqlite".to_string());

    let mut conn_opts = ConnectOptions::new(format!("sqlite://{SQLITE_DIR}/{db_name}?mode=rwc"));
    conn_opts
        .max_connections(1)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(30))
        .sqlx_logging_level(LevelFilter::Trace);
    let db = Database::connect(conn_opts).await?;
    db.execute_unprepared(
        "
        PRAGMA foreign_keys = ON;           -- SQLite ignores every FK in the schema without this
        PRAGMA journal_mode = WAL;          -- read/write concurrency; persistent on the db file
        PRAGMA synchronous = NORMAL;        -- fsync at WAL checkpoint, not every write
        PRAGMA busy_timeout = 5000;         -- wait up to 5s for the write lock before SQLITE_BUSY
        PRAGMA wal_autocheckpoint = 1000;   -- checkpoint every 1000 pages (~1MB WAL)
        PRAGMA wal_checkpoint(TRUNCATE);    -- truncate any massive WAL left by a previous run
    ",
    )
    .await?;
    copy_sqlite(&db, &db_name).await?;
    Ok(db)
}

/// Copy the SQLite database `db_name`, open as `db`, if a migration is
/// pending: best effort, with the outcome in the log.
async fn copy_sqlite(db: &DatabaseConnection, db_name: &str) -> anyhow::Result<()> {
    let Some(first) = backup::first_pending(db).await? else {
        return Ok(());
    };
    let dir = Path::new(SQLITE_DIR);
    let way_back = |copy: &str| {
        format!(
            "To go back to the previous version, stop the server, move {copy} to \
             {SQLITE_DIR}/{db_name}, and delete {SQLITE_DIR}/{db_name}-wal and \
             {SQLITE_DIR}/{db_name}-shm. Move the copy rather than copy it, so that the next \
             upgrade makes a fresh copy."
        )
    };
    match backup::sqlite(db, dir, db_name, &first).await {
        Ok(Backup::Made { copy }) => warn!(
            "Upgrading the database. A copy of it as it was is in {copy}. {}",
            way_back(&copy)
        ),
        Ok(Backup::Found { copy }) => info!(
            "Upgrading the database. The copy in {copy} was made at the first attempt of this \
             upgrade. It is older than the database if the server ran since then. {}",
            way_back(&copy)
        ),
        Err(e) => warn!(
            "Upgrading the database without a copy of it, as the copy failed: {e:#}. To keep \
             a copy at the next upgrade, make room in {SQLITE_DIR}/ for one as large as the \
             database, or copy {SQLITE_DIR}/{db_name} by hand before that upgrade."
        ),
    }
    Ok(())
}

/// The Postgres server and database that `DB_*` name.
struct PgServer {
    user: String,
    password: String,
    host: String,
    /// `DB_NAME` as written: the URL's path, which sqlx percent-decodes.
    database: String,
}

impl PgServer {
    fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            user: required_env(aurcache_common::server_env::DB_USER)?,
            password: required_env(aurcache_common::server_env::DB_PWD)?,
            host: required_env(aurcache_common::server_env::DB_HOST)?,
            database: aurcache_common::server_env::DB_NAME
                .get()
                .unwrap_or_else(|_| "postgres".to_string()),
        })
    }

    /// Connect to `database` on this server.
    async fn connect(&self, database: &str) -> Result<DatabaseConnection, sea_orm::DbErr> {
        // Encoded, never raw: a password containing `@`, `:` or `%`
        // would corrupt a formatted URL or fail to parse. Local helper
        // rather than a crate: it is fifteen lines with a test, and the
        // only alternative here is a new dependency for one call.
        let conn_str = format!(
            "postgres://{}:{}@{}/{database}",
            encode_userinfo(&self.user),
            encode_userinfo(&self.password),
            self.host,
        );
        let mut conn_opts = ConnectOptions::new(conn_str);
        conn_opts.sqlx_logging_level(LevelFilter::Trace);
        Database::connect(conn_opts).await
    }

    /// Connect to this server's own database.
    ///
    /// When Postgres refuses the password and it looks percent-encoded, this
    /// tries it decoded, and keeps the decoded password if Postgres takes it.
    /// 0.5.0 put `DB_PWD` into the URL as written, so its users encoded a
    /// password by hand. The server encodes it itself now.
    async fn log_in(&mut self) -> Result<DatabaseConnection, sea_orm::DbErr> {
        let refused = match self.connect(&self.database).await {
            Err(e) if sqlstate::of(&e).as_deref() == Some(sqlstate::INVALID_PASSWORD) => e,
            connected => return connected,
        };
        let Some(decoded) = percent_decoded(&self.password) else {
            return Err(refused);
        };
        let encoded = std::mem::replace(&mut self.password, decoded);
        match self.connect(&self.database).await {
            Ok(db) => {
                warn!(
                    "DB_PWD looks percent-encoded. AURCache encodes it itself, so set the plain \
                     password. AURCache logged in with DB_PWD decoded. See {}/overview/\
                     upgrading#from-0-5",
                    aurcache_common::docs::URL
                );
                Ok(db)
            }
            Err(_) => {
                self.password = encoded;
                Err(refused)
            }
        }
    }
}

/// A database of the server other than `database`, its own as the connection
/// names it, to copy it from.
///
/// `postgres`, which every server has, unless that is `database`. Then
/// `template1`, which every server has too, but while a session is connected
/// to it, a plain `CREATE DATABASE` from another client fails.
fn maintenance_database(database: &str) -> &'static str {
    if database == "postgres" {
        "template1"
    } else {
        "postgres"
    }
}

/// Open the Postgres database, copied aside first if a migration is pending.
async fn open_postgres() -> anyhow::Result<DatabaseConnection> {
    let mut server = PgServer::from_env()?;
    let db = server.log_in().await?;
    warn_on_stale_collations(&db).await;
    let Some(first) = backup::first_pending(&db).await? else {
        return Ok(db);
    };
    // DB_NAME as sqlx decoded it, which is the name Postgres knows.
    let database = backup::current_database(&db).await?;
    // Postgres copies a database only while no session is connected to it,
    // this server's own included.
    db.close().await?;
    let copy = backup::postgres_copy_name(&database, &first);
    match backup_postgres(&server, &database, copy).await {
        Ok(Backup::Made { copy }) => warn!(
            "Upgrading the database. A copy of it as it was is the database {copy}. To go \
             back to the previous version, set DB_NAME={}.",
            encode_userinfo(&copy)
        ),
        Ok(Backup::Found { copy }) => info!(
            "Upgrading the database. The copy, the database {copy}, was made at the first \
             attempt of this upgrade. It is older than the database if the server ran since \
             then. To go back to the previous version, set DB_NAME={}.",
            encode_userinfo(&copy)
        ),
        Err(failed) => warn!(
            "Upgrading the database without a copy of it, as {}",
            failed.advice(&server.user)
        ),
    }
    Ok(server.connect(&server.database).await?)
}

/// Why the copy of a Postgres database was not made.
#[derive(Debug)]
enum CopyFailed {
    /// Connecting to the database to copy it from failed.
    Connect {
        maintenance: &'static str,
        error: sea_orm::DbErr,
    },
    /// `CREATE DATABASE` failed.
    Create(sea_orm::DbErr),
}

impl CopyFailed {
    /// The cause, then what lets the next upgrade copy the database, for
    /// the role `user`.
    fn advice(&self, user: &str) -> String {
        match self {
            Self::Connect { maintenance, error } => format!(
                "connecting to the database {maintenance} to copy it from failed: {error}. To \
                 keep a copy at the next upgrade, let the role {user} connect to {maintenance}, \
                 or dump the database with pg_dump before that upgrade."
            ),
            Self::Create(error) => format!(
                "the copy failed: {error}. To keep a copy at the next upgrade, give the role \
                 {user} the CREATEDB privilege and stop every other session on the database \
                 before that upgrade, or dump the database with pg_dump before it."
            ),
        }
    }
}

/// Copy `server`'s database, named `database`, to `copy`, from another
/// database of the same server.
async fn backup_postgres(
    server: &PgServer,
    database: &str,
    copy: String,
) -> Result<Backup, CopyFailed> {
    let maintenance = maintenance_database(database);
    let connection = server
        .connect(maintenance)
        .await
        .map_err(|error| CopyFailed::Connect { maintenance, error })?;
    let made = backup::postgres(&connection, database, copy)
        .await
        .map_err(CopyFailed::Create);
    if let Err(e) = connection.close().await {
        debug!("could not close the maintenance connection: {e}");
    }
    made
}

#[cfg(test)]
mod tests {
    use super::{encode_userinfo, percent_decoded};

    /// The characters that structure a URL must not survive into userinfo:
    /// `@` would start a host, `:` a port, `%` an escape.
    #[test]
    fn userinfo_encoding_escapes_url_structure() {
        assert_eq!(encode_userinfo("user"), "user");
        assert_eq!(encode_userinfo("p@ss:w%rd"), "p%40ss%3Aw%25rd");
        assert_eq!(encode_userinfo("a/b?c#d"), "a%2Fb%3Fc%23d");
    }

    /// What a URL parser made of a password that 0.5.0 put into the URL as
    /// written.
    #[test]
    fn a_percent_encoded_password_decodes() {
        assert_eq!(
            percent_decoded("p%40ss%3Aword").as_deref(),
            Some("p@ss:word")
        );
        assert_eq!(percent_decoded("caf%C3%A9").as_deref(), Some("café"));
        assert_eq!(percent_decoded("100%25").as_deref(), Some("100%"));
        assert_eq!(percent_decoded("50%_off%2F").as_deref(), Some("50%_off/"));
    }

    /// Only a `%` followed by two hex digits is an escape.
    #[test]
    fn a_percent_without_two_hex_digits_stays() {
        assert_eq!(percent_decoded("p%40%+1").as_deref(), Some("p@%+1"));
        assert_eq!(percent_decoded("%-1%41").as_deref(), Some("%-1A"));
    }

    /// Nothing to decode, or bytes that are no text: nothing to try.
    #[test]
    fn a_password_without_an_escape_has_no_decoded_form() {
        for password in ["plain", "100%", "%zz", "%4", "%FF", "%+1", "%-1"] {
            assert_eq!(percent_decoded(password), None, "{password}");
        }
    }

    /// The encoding that the server applies undoes the decoding.
    #[test]
    fn decoding_reverses_the_encoding() {
        for password in ["p@ss:w%rd", "a/b?c#d", "é 漢"] {
            assert_eq!(
                percent_decoded(&encode_userinfo(password)).as_deref(),
                Some(password)
            );
        }
    }
}
