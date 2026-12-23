use aurcache_common::server_env::DB_TYPE;
use sea_orm::DbBackend;

/// The `DB_TYPE` that opens PostgreSQL, in this case only.
const POSTGRESQL: &str = "POSTGRESQL";
/// The documented `DB_TYPE` for SQLite, which any other value also opens.
const SQLITE: &str = "SQLITE";

/// The database that the server opens, from `DB_TYPE`.
///
/// Logs a warning for a value that is not documented, so call it once, at
/// startup.
#[must_use]
pub fn database_type() -> DbBackend {
    let value = DB_TYPE
        .get_os()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(warning) = undocumented(&value) {
        tracing::warn!("{warning}");
    }
    backend(&value)
}

/// PostgreSQL for exactly `POSTGRESQL`, SQLite for anything else.
fn backend(value: &str) -> DbBackend {
    if value == POSTGRESQL {
        DbBackend::Postgres
    } else {
        DbBackend::Sqlite
    }
}

/// The warning for a `DB_TYPE` of `value`, unless the value is documented
/// or empty. The server has opened SQLite for such a value all along, so the
/// fix keeps that database.
fn undocumented(value: &str) -> Option<String> {
    if [POSTGRESQL, SQLITE, ""].contains(&value) {
        return None;
    }
    Some(format!(
        "{DB_TYPE} is {value:?}, which is not {POSTGRESQL}, so the server uses SQLite. To keep \
         this database, set {DB_TYPE} to {SQLITE}, or unset it. {POSTGRESQL} opens a different \
         database, which does not have this data."
    ))
}

#[cfg(test)]
mod tests {
    use super::{backend, undocumented};
    use sea_orm::DbBackend;

    /// As 0.5.0 and 0.6.0 read it: only the exact spelling opens PostgreSQL.
    #[test]
    fn only_postgresql_in_capitals_opens_postgres() {
        assert_eq!(backend("POSTGRESQL"), DbBackend::Postgres);
        for value in ["", "SQLITE", "postgresql", "postgres", " POSTGRESQL"] {
            assert_eq!(backend(value), DbBackend::Sqlite, "{value:?}");
        }
    }

    #[test]
    fn an_undocumented_value_says_how_to_fix_it() {
        for value in ["", "SQLITE", "POSTGRESQL"] {
            assert_eq!(undocumented(value), None, "{value:?}");
        }
        assert_eq!(
            undocumented("postgres").as_deref(),
            Some(
                "DB_TYPE is \"postgres\", which is not POSTGRESQL, so the server uses SQLite. \
                 To keep this database, set DB_TYPE to SQLITE, or unset it. POSTGRESQL opens a \
                 different database, which does not have this data."
            )
        );
    }
}
