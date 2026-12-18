//! Starting transactions that read before they write, or that only read.

use sea_orm::{
    DatabaseConnection, DatabaseTransaction, DbErr, IsolationLevel, SqliteTransactionMode,
    TransactionOptions, TransactionTrait,
};

/// Begin a transaction that reads and then writes, taking SQLite's write lock
/// up front.
///
/// SQLite's default `BEGIN` is deferred: the transaction reads from a snapshot
/// and asks for the write lock only at its first write. Under WAL, when another
/// connection has committed since that snapshot was taken, the upgrade fails at
/// once with `SQLITE_BUSY_SNAPSHOT`, and `busy_timeout` cannot help: waiting
/// would not make the snapshot current. `BEGIN IMMEDIATE` takes the lock before
/// the first read, waiting for it under `busy_timeout` like any other writer.
///
/// A transaction whose first statement is a write does not need this. The mode
/// is SQLite's alone; Postgres ignores it, and a nested call is a savepoint.
pub async fn begin_write<C: TransactionTrait>(db: &C) -> Result<C::Transaction, DbErr> {
    db.begin_with_options(TransactionOptions {
        sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
        ..Default::default()
    })
    .await
}

/// Begin a transaction in which every read sees the same snapshot of the
/// database.
///
/// Postgres needs `REPEATABLE READ`. Its default level, `READ COMMITTED`,
/// takes a new snapshot for each statement. An SQLite transaction already
/// keeps the snapshot of its first read until it ends. sea-orm ignores the
/// level on SQLite and logs a warning.
///
/// This takes a connection and not a transaction: Postgres sets the level only
/// at the start of a top-level transaction.
pub async fn begin_snapshot(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    db.begin_with_options(TransactionOptions {
        isolation_level: Some(IsolationLevel::RepeatableRead),
        ..Default::default()
    })
    .await
}
