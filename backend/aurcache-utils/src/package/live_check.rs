use crate::package::delete::package_delete;
use crate::package::orphans::{self, Graph};
use crate::repository::Repository;
use crate::snapshot::SnapshotStore;
use aurcache_db::helpers::time::now_secs;
use aurcache_db::packages;
use aurcache_db::prelude::Packages;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use std::collections::HashSet;

/// What [`live_check`] does with the packages it finds nothing needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Collect {
    /// Delete them at once: someone asked for what held them up to go. All
    /// are marked first, from now unless a package already has a mark, which
    /// it keeps. One that an orphan in its grace reaches stays, marked. One
    /// that an unmarked package reaches makes the delete fail.
    Now,
    /// Mark them orphaned, for [`orphans::sweep`] to delete once they have
    /// stayed unneeded for the grace period: a graph change dropped them, and
    /// undoing it should not cost a rebuild.
    Delayed,
}

/// Live-check what `from` was holding up: collect everything those packages
/// reach that no directly requested package still needs, and take back any
/// orphan that a requested package reaches again.
///
/// Reachability from the requested packages, rather than a per-package "does
/// anything still depend on me": that question cannot collect a dependency
/// cycle, because every package in one has a dependent — the next package
/// around the cycle. Two packages that only need each other would answer "keep
/// me" forever and stay in the database with nothing above them, which is what
/// this walks past.
///
/// The candidate set is still only what `from` reaches, so a change collects
/// what it orphaned and nothing else. Sweeping the whole graph would also pick
/// up rows an unrelated concurrent add has inserted but not yet linked up.
///
/// `hold` counts as needed beside the requested packages: a package in the
/// middle of an update is never collected from under it, even when a cycle
/// leads back to it. It takes nothing back, though: updating an orphan by hand
/// does not make it needed.
///
/// [`Collect::Now`] deletes in one [`package_delete`], which is what lets a
/// chain or a cycle go at once: each member is still depended on, but only by
/// others going with it. [`Collect::Delayed`] marks them, keeping the time of
/// a package already marked.
pub async fn live_check(
    db: &DatabaseConnection,
    store: &SnapshotStore,
    repo: &Repository,
    from: &[i32],
    hold: &[i32],
    collect: Collect,
) -> anyhow::Result<()> {
    let graph = Graph::load(db).await?;
    // Even when `from` is empty: an update that dropped nothing relies on it
    // to take back the orphans that it linked.
    orphans::take_back(db, &graph).await?;

    let held = graph.reachable_from(hold.iter().copied());
    let unneeded: HashSet<i32> = graph
        .reachable_from(from.iter().copied())
        .into_iter()
        .filter(|id| !graph.needed().contains(id) && !held.contains(id))
        .collect();
    let now = now_secs();
    match collect {
        Collect::Delayed => orphans::mark(db, &unneeded, now).await?,
        Collect::Now => {
            // All marked first, so a failed delete still leaves them to the
            // sweep. What an orphan in its grace still needs stays marked.
            orphans::mark(db, &unneeded, now).await?;
            let doomed: Vec<i32> = graph.unheld_by_orphans(&unneeded).into_iter().collect();
            package_delete(db, store, repo, &doomed).await?;
        }
    }
    Ok(())
}

/// "Remove" a package: clear its directly_requested flag, then live-check it.
///
/// So a package something still depends on keeps everything -- rows,
/// artifacts, checkout -- and only stops being requested. One that only an
/// orphan still needs is marked, from now unless it already has a mark, which
/// it keeps: the sweep deletes it once that mark's grace is over and nothing
/// staying needs it.
pub async fn package_remove(
    db: &DatabaseConnection,
    store: &SnapshotStore,
    repo: &Repository,
    pkg_id: i32,
) -> anyhow::Result<()> {
    let pkg = Packages::find_by_id(pkg_id)
        .one(db)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Package id {pkg_id} not found"))?;

    let mut active: packages::ActiveModel = pkg.into();
    active.directly_requested = Set(false);
    active.save(db).await?;

    live_check(db, store, repo, &[pkg_id], &[], Collect::Now).await
}
