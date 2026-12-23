//! Postgres's error codes (SQLSTATE), for the errors that the server answers
//! in a way of its own.

use sea_orm::{DbErr, RuntimeErr};

/// `invalid_password`: the server refused the password, or the user.
pub const INVALID_PASSWORD: &str = "28P01";

/// `duplicate_database`: `CREATE DATABASE` found the name taken.
pub const DUPLICATE_DATABASE: &str = "42P04";

/// The SQLSTATE of `error`, if the database reported one.
#[must_use]
pub fn of(error: &DbErr) -> Option<String> {
    let (DbErr::Conn(RuntimeErr::SqlxError(error))
    | DbErr::Exec(RuntimeErr::SqlxError(error))
    | DbErr::Query(RuntimeErr::SqlxError(error))) = error
    else {
        return None;
    };
    Some(error.as_database_error()?.code()?.into_owned())
}

#[cfg(test)]
mod tests {
    use super::of;
    use sea_orm::DbErr;

    #[test]
    fn an_error_from_elsewhere_has_none() {
        assert_eq!(of(&DbErr::Custom("no".into())), None);
    }
}
