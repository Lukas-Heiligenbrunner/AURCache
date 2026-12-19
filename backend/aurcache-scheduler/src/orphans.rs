//! Deleting dependencies that have stayed unneeded for a grace period.
//!
//! A change to a package's dependencies only marks what it leaves unneeded
//! (see [`live_check`](aurcache_utils::package::live_check::live_check)), so
//! that undoing the change finds the dependency still built. This job deletes
//! what is still unneeded once it has been for `ORPHAN_GRACE`.

use aurcache_activitylog::events::Event;
use aurcache_utils::package::orphans::{Swept, sweep};
use aurcache_utils::repository::Repository;
use aurcache_utils::snapshot::SnapshotStore;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::info;

/// How long an orphan is kept by default: a day, long enough to notice and
/// undo a change that dropped it by mistake.
const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

fn grace() -> Duration {
    crate::env_duration(aurcache_common::server_env::ORPHAN_GRACE, DEFAULT_GRACE)
}

/// Spawn the sweep loop, which makes its first pass at once: a server that
/// restarts more often than the interval would otherwise never make one.
pub fn start_orphan_sweep(
    db: sea_orm::DatabaseConnection,
    store: Arc<SnapshotStore>,
    repo: Arc<Repository>,
) -> JoinHandle<()> {
    let grace = grace();
    let interval = crate::sweep_interval(grace);
    tokio::spawn(async move {
        info!(
            "Orphan sweep started (grace {}s, every {}s)",
            grace.as_secs(),
            interval.as_secs()
        );
        loop {
            match sweep(&db, &store, &repo, grace).await {
                Ok(Swept {
                    deleted: 0,
                    needed_again: 0,
                }) => {}
                // Each deletion is in the activity log, by name.
                Ok(Swept {
                    deleted,
                    needed_again,
                }) => info!("orphans: {deleted} deleted, {needed_again} needed again"),
                // Nothing was deleted; the next pass tries again.
                Err(e) => repo.log().emit(Event::OrphanSweepFailed {
                    error: format!("{e:#}"),
                }),
            }
            tokio::time::sleep(interval).await;
        }
    })
}
