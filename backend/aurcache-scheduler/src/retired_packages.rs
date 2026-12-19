//! Deleting package files the repository stopped listing, once no client can
//! still be about to download them.
//!
//! Publishing a new version takes the old one out of `repo.db` straight away
//! but leaves its file in place: a client that ran `pacman -Sy` just before
//! still has the old `repo.db`, and asks for the old file. This job deletes
//! such files once they have been unlisted for `RETIRED_PACKAGE_GRACE` (see
//! [`Repository::sweep`]).

use aurcache_activitylog::events::Event;
use aurcache_utils::repository::Repository;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::info;

/// How long a retired package file stays downloadable, by default: a day,
/// comfortably longer than any upgrade takes between syncing and downloading.
const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

fn grace() -> Duration {
    crate::env_duration(
        aurcache_common::server_env::RETIRED_PACKAGE_GRACE,
        DEFAULT_GRACE,
    )
}

/// Spawn the sweep loop.
pub fn start_retired_package_sweep(
    db: sea_orm::DatabaseConnection,
    repo: Arc<Repository>,
) -> JoinHandle<()> {
    let grace = grace();
    let interval = crate::sweep_interval(grace);
    tokio::spawn(async move {
        info!(
            "Retired package sweep started (grace {}s, every {}s)",
            grace.as_secs(),
            interval.as_secs()
        );
        loop {
            tokio::time::sleep(interval).await;
            match repo.sweep(&db, grace).await {
                Ok(0) => {}
                // What went is recorded by the sweep itself, by name.
                Ok(deleted) => info!("deleted {deleted} retired package file(s)"),
                Err(e) => repo.log().emit(Event::RepoSweepFailed {
                    error: format!("{e:#}"),
                }),
            }
        }
    })
}
