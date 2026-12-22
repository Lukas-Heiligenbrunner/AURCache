//! A copy of the database as it was, made before migrations change it.
//!
//! A migration is one way: an older server refuses to start on what it
//! leaves. The copy is how to go back, so it is made before the first
//! migration that a start applies, and named after that migration. A start
//! after a failed upgrade finds that copy and keeps it.

use crate::helpers::collation::quote_ident;
use crate::helpers::sqlstate;
use crate::migration::Migrator;
use anyhow::Context;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement};
use sea_orm_migration::{MigrationName, MigrationStatus, MigratorTrait};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The first pending migration of `db`, if `db` has data to keep. The copy
/// is named after it.
///
/// `None` when nothing is pending, and for a new database: every migration
/// pending means that nothing is there to copy. Reads only, so that the copy
/// is of the database exactly as it was.
pub async fn first_pending(db: &DatabaseConnection) -> Result<Option<String>, DbErr> {
    let migrations = Migrator::get_migration_with_status_read_only(db).await?;
    let is_pending =
        |migration: &sea_orm_migration::Migration| migration.status() == MigrationStatus::Pending;
    if migrations.iter().all(is_pending) {
        return Ok(None);
    }
    Ok(migrations
        .iter()
        .find(|migration| is_pending(migration))
        .map(|migration| migration.name().to_string()))
}

/// What came of copying a database before a migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backup {
    /// The copy was made now.
    Made { copy: String },
    /// A copy of that name was already there, from an earlier start.
    Found { copy: String },
}

impl Backup {
    /// The copy's path or database name.
    #[must_use]
    pub fn copy(&self) -> &str {
        match self {
            Self::Made { copy } | Self::Found { copy } => copy,
        }
    }
}

/// The paths that count as the copy of SQLite database `dir/name` before
/// `migration`, the one this server makes first.
fn sqlite_copies(dir: &Path, name: &str, migration: &str) -> Vec<PathBuf> {
    let mut copies = vec![dir.join(format!("{name}.before-{migration}"))];
    // 0.6.0 named its copy before this migration differently.
    if migration == from_0_5() {
        copies.push(dir.join(format!("{name}.pre-upgrade")));
    }
    copies
}

/// Copy the SQLite database `dir/name`, open as `db`, to
/// `dir/<name>.before-<migration>`, unless that copy is there already.
///
/// The copy is written under a temporary name in `dir` and renamed when
/// complete, so that a copy that failed part way never counts as found.
pub async fn sqlite(
    db: &DatabaseConnection,
    dir: &Path,
    name: &str,
    migration: &str,
) -> anyhow::Result<Backup> {
    let copies = sqlite_copies(dir, name, migration);
    if let Some(found) = copies.iter().find(|path| path.exists()) {
        return Ok(Backup::Found {
            copy: found.display().to_string(),
        });
    }
    let copy = &copies[0];
    let partial = partial_path(copy);
    // Left by a start that was killed while copying. `VACUUM INTO` refuses a
    // file that is not empty.
    remove_if_present(&partial)?;
    // `VACUUM INTO` writes into an empty file that is there and keeps its
    // mode. A file that it creates would take the umask's mode, which can
    // let other users read a database kept to its owner.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_MODE)
        .open(&partial)
        .with_context(|| format!("creating {}", partial.display()))?;
    let vacuumed = db
        .execute_unprepared(&format!(
            "VACUUM INTO '{}'",
            partial.display().to_string().replace('\'', "''")
        ))
        .await
        .map(drop)
        .map_err(anyhow::Error::from);
    put_in_place(vacuumed, &partial, copy)?;
    Ok(Backup::Made {
        copy: copy.display().to_string(),
    })
}

/// The mode of an SQLite copy: read and write for its owner only.
const PRIVATE_MODE: u32 = 0o600;

/// Where the copy `copy` is written before it is complete.
fn partial_path(copy: &Path) -> PathBuf {
    let mut partial = copy.as_os_str().to_owned();
    partial.push(".partial");
    PathBuf::from(partial)
}

fn remove_if_present(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Rename `partial` to `copy` once `written` says that it is complete, and
/// remove it otherwise.
///
/// `partial` is synced before the rename and its directory after it, as
/// `VACUUM INTO` syncs nothing: a crash then cannot leave a `copy` that is
/// not whole.
fn put_in_place(written: anyhow::Result<()>, partial: &Path, copy: &Path) -> anyhow::Result<()> {
    let synced = written.and_then(|()| sync(partial));
    if let Err(e) = synced {
        if let Err(removing) = remove_if_present(partial) {
            tracing::warn!("{removing:#}");
        }
        return Err(e);
    }
    std::fs::rename(partial, copy)
        .with_context(|| format!("renaming {} to {}", partial.display(), copy.display()))?;
    // The copy is whole by now, whether the rename is on disk or not.
    let dir = copy
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Err(e) = sync(dir) {
        tracing::warn!("{e:#}");
    }
    Ok(())
}

/// Write what the kernel holds of the file or directory `path` to disk.
fn sync(path: &Path) -> anyhow::Result<()> {
    std::fs::File::open(path)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("syncing {}", path.display()))
}

fn from_0_5() -> String {
    crate::migration::m20261008_000000_from_0_5::Migration
        .name()
        .to_string()
}

/// The longest name Postgres keeps whole, in bytes. It cuts a longer one.
const MAX_IDENTIFIER_BYTES: usize = 63;

/// How many hex digits of the database name's SHA-256 a shortened copy name
/// keeps, so that two long names that start the same get two copy names.
const NAME_DIGEST_DIGITS: usize = 8;

/// The name of the copy of Postgres database `database` made before
/// `migration`: `<database>_before_<migration>`.
///
/// A name longer than [`MAX_IDENTIFIER_BYTES`] keeps the migration's name
/// whole, which tells two copies of one database apart. The database name is
/// cut instead, and followed by a digest of it in full:
/// `<start of database>_<digest>_before_<migration>`.
#[must_use]
pub fn postgres_copy_name(database: &str, migration: &str) -> String {
    let suffix = format!("_before_{migration}");
    let mut name = format!("{database}{suffix}");
    if name.len() > MAX_IDENTIFIER_BYTES {
        let digest = aurcache_common::digest::sha256_hex(database);
        let tag = format!("_{}", &digest[..NAME_DIGEST_DIGITS]);
        let end = database
            .floor_char_boundary(MAX_IDENTIFIER_BYTES.saturating_sub(suffix.len() + tag.len()));
        name = format!("{}{tag}{suffix}", &database[..end]);
    }
    // Only a migration name longer than the limit leaves no room at all.
    name.truncate(name.floor_char_boundary(MAX_IDENTIFIER_BYTES));
    name
}

/// The name of the database that `db` is connected to, as the server has
/// it: `DB_NAME` after sqlx decoded the URL.
pub async fn current_database(db: &DatabaseConnection) -> Result<String, DbErr> {
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT current_database() AS name",
        ))
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("current_database()".into()))?;
    row.try_get("", "name")
}

/// The statement that copies `database` to `copy`, closed to every role.
///
/// A copy with `TEMPLATE` is of the files, which keeps everything but the
/// owner and the privileges: the copy belongs to whoever makes it, and every
/// role may connect to it once it accepts connections. So it accepts none
/// until [`postgres_restrict_statement`] has run. Postgres refuses the copy
/// while another session is connected to `database`. sea-query has no
/// `CREATE DATABASE`, so the names are quoted here.
#[must_use]
pub fn postgres_copy_statement(database: &str, copy: &str) -> String {
    format!(
        "CREATE DATABASE {} TEMPLATE {} ALLOW_CONNECTIONS false",
        quote_ident(copy),
        quote_ident(database)
    )
}

/// The statement that keeps roles other than the owner out of `copy`.
#[must_use]
pub fn postgres_restrict_statement(copy: &str) -> String {
    format!(
        "REVOKE CONNECT ON DATABASE {} FROM PUBLIC",
        quote_ident(copy)
    )
}

/// The statement that lets the roles that may connect to `copy` connect.
#[must_use]
pub fn postgres_open_statement(copy: &str) -> String {
    format!(
        "ALTER DATABASE {} ALLOW_CONNECTIONS true",
        quote_ident(copy)
    )
}

/// Run [`postgres_copy_statement`] on `maintenance`, a connection to another
/// database of the same server, then [`postgres_restrict_statement`] and
/// [`postgres_open_statement`], with a warning if either fails.
///
/// The copy accepts connections only once it is restricted. Both statements
/// run on a copy that is there already too, as a start that stopped between
/// them left it closed. A copy that stays closed is still whole.
pub async fn postgres(
    maintenance: &DatabaseConnection,
    database: &str,
    copy: String,
) -> Result<Backup, DbErr> {
    let backup = match maintenance
        .execute_unprepared(&postgres_copy_statement(database, &copy))
        .await
    {
        Ok(_) => Backup::Made { copy },
        Err(error) if sqlstate::of(&error).as_deref() == Some(sqlstate::DUPLICATE_DATABASE) => {
            Backup::Found { copy }
        }
        Err(error) => return Err(error),
    };
    open_to_owner(maintenance, backup.copy()).await;
    Ok(backup)
}

/// Restrict `copy` to its owner, then let it accept connections: best
/// effort, with a warning that says what to run when a statement fails.
///
/// The warning names both statements: a `REVOKE` by a role that does not own
/// the copy changes nothing and fails only the `ALTER DATABASE` after it.
async fn open_to_owner(maintenance: &DatabaseConnection, copy: &str) {
    let restrict = postgres_restrict_statement(copy);
    let open = postgres_open_statement(copy);
    let opened = match maintenance.execute_unprepared(&restrict).await {
        Ok(_) => maintenance.execute_unprepared(&open).await,
        Err(e) => Err(e),
    };
    if let Err(e) = opened {
        tracing::warn!(
            "The copy {copy} accepts no connection, as keeping it to its owner and opening it \
             failed: {e}. To use the copy, run `{restrict}` and then `{open}` as its owner."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::Database;
    use std::os::unix::fs::PermissionsExt;

    /// A file database in `dir` named `name`, with the first `applied`
    /// migrations, or none.
    async fn database(dir: &Path, name: &str, applied: Option<u32>) -> DatabaseConnection {
        let url = format!("sqlite://{}?mode=rwc", dir.join(name).display());
        let db = Database::connect(url).await.unwrap();
        if let Some(applied) = applied {
            Migrator::up(&db, Some(applied)).await.unwrap();
        }
        db
    }

    /// The migrations of upstream 0.5.0, which every later one follows.
    const UPSTREAM: u32 = 7;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_pending_migration_copies_the_database_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path(), "db.sqlite", Some(UPSTREAM)).await;
        let first = first_pending(&db).await.unwrap().unwrap();
        assert_eq!(first, from_0_5());
        let copy = dir.path().join(format!("db.sqlite.before-{}", from_0_5()));

        let made = sqlite(&db, dir.path(), "db.sqlite", &first).await.unwrap();
        assert_eq!(
            made,
            Backup::Made {
                copy: copy.display().to_string()
            }
        );
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, PRIVATE_MODE, "{mode:o}");
        let copied = database(
            dir.path(),
            copy.file_name().unwrap().to_str().unwrap(),
            None,
        )
        .await;
        assert_eq!(first_pending(&copied).await.unwrap(), Some(from_0_5()));

        // A later start keeps the first copy.
        std::fs::write(&copy, "first").unwrap();
        assert_eq!(
            sqlite(&db, dir.path(), "db.sqlite", &first).await.unwrap(),
            Backup::Found {
                copy: copy.display().to_string()
            }
        );
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "first");
    }

    /// A copy that a killed start left half written is not a copy: it is
    /// written again, and only the whole copy has the copy's name.
    #[tokio::test]
    async fn a_partial_copy_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path(), "db.sqlite", Some(UPSTREAM)).await;
        let copy = dir.path().join(format!("db.sqlite.before-{}", from_0_5()));
        let partial = partial_path(&copy);
        std::fs::write(&partial, "half a database").unwrap();

        assert_eq!(
            sqlite(&db, dir.path(), "db.sqlite", &from_0_5())
                .await
                .unwrap(),
            Backup::Made {
                copy: copy.display().to_string()
            }
        );
        assert!(!partial.exists());
        let copied = database(
            dir.path(),
            copy.file_name().unwrap().to_str().unwrap(),
            None,
        )
        .await;
        assert_eq!(first_pending(&copied).await.unwrap(), Some(from_0_5()));
    }

    /// A copy that failed part way, such as on a full disk, is removed, and
    /// leaves nothing under the copy's name.
    #[test]
    fn a_failed_copy_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("db.sqlite.before-m1");
        let partial = partial_path(&copy);
        std::fs::write(&partial, "half a database").unwrap();

        let failed = put_in_place(Err(anyhow::anyhow!("disk full")), &partial, &copy);

        assert_eq!(failed.unwrap_err().to_string(), "disk full");
        assert!(names(dir.path()).is_empty(), "{:?}", names(dir.path()));
    }

    /// A start of 0.6.0 that failed in the upgrade from 0.5.0 left its copy
    /// under another name. That copy is the database as 0.5.0 left it.
    #[tokio::test]
    async fn the_copy_of_0_6_counts_for_the_upgrade_from_0_5() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path(), "db.sqlite", Some(UPSTREAM)).await;
        let legacy = dir.path().join("db.sqlite.pre-upgrade");
        std::fs::write(&legacy, "0.5.0").unwrap();

        assert_eq!(
            sqlite(&db, dir.path(), "db.sqlite", &from_0_5())
                .await
                .unwrap(),
            Backup::Found {
                copy: legacy.display().to_string()
            }
        );
        assert_eq!(names(dir.path()).len(), 2);
    }

    #[tokio::test]
    async fn nothing_pending_or_a_new_database_has_nothing_to_copy() {
        let dir = tempfile::tempdir().unwrap();
        let all = u32::try_from(Migrator::migrations().len()).unwrap();
        let current = database(dir.path(), "current.sqlite", Some(all)).await;
        let new = database(dir.path(), "new.sqlite", None).await;

        assert_eq!(first_pending(&current).await.unwrap(), None);
        assert_eq!(first_pending(&new).await.unwrap(), None);
    }

    #[test]
    fn a_postgres_copy_is_named_after_the_database_and_the_migration() {
        assert_eq!(
            postgres_copy_name("postgres", "m20261218_000000_orphaned_at"),
            "postgres_before_m20261218_000000_orphaned_at"
        );
    }

    /// The migration name stays whole, and the database name is cut on a
    /// character boundary, followed by a digest of it in full.
    #[test]
    fn a_long_postgres_copy_name_is_cut_from_the_database_name() {
        let migration = "m20261218_000000_orphaned_at";
        let name = postgres_copy_name(&"é".repeat(40), migration);
        assert!(name.len() <= MAX_IDENTIFIER_BYTES, "{name}");
        assert!(name.ends_with(&format!("_before_{migration}")), "{name}");
        assert!(name.starts_with(&"é".repeat(8)), "{name}");

        let long_migration = "m".repeat(80);
        assert_eq!(
            postgres_copy_name("db", &long_migration).len(),
            MAX_IDENTIFIER_BYTES
        );
    }

    /// Two long names that only differ past the cut get two copy names.
    #[test]
    fn long_names_that_start_the_same_get_their_own_copies() {
        let migration = "m20261218_000000_orphaned_at";
        let first = postgres_copy_name("customer-production-aurcache-region1", migration);
        let second = postgres_copy_name("customer-production-aurcache-region2", migration);
        assert_ne!(first, second);
        assert!(first.len() <= MAX_IDENTIFIER_BYTES, "{first}");
        assert!(second.len() <= MAX_IDENTIFIER_BYTES, "{second}");
    }

    #[test]
    fn the_postgres_statements_quote_the_names() {
        assert_eq!(
            postgres_copy_statement("my\"db", "my\"db_before_m1"),
            r#"CREATE DATABASE "my""db_before_m1" TEMPLATE "my""db" ALLOW_CONNECTIONS false"#
        );
        assert_eq!(
            postgres_restrict_statement("my\"db_before_m1"),
            r#"REVOKE CONNECT ON DATABASE "my""db_before_m1" FROM PUBLIC"#
        );
        assert_eq!(
            postgres_open_statement("my\"db_before_m1"),
            r#"ALTER DATABASE "my""db_before_m1" ALLOW_CONNECTIONS true"#
        );
    }
}
