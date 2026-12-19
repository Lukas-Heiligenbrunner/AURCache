//! What a removal or a graph change collects, what the orphan sweep deletes,
//! and what both leave alone.

use aurcache_activitylog::activity_utils::ActivityLog;
use aurcache_common::build_state::BuildState;
use aurcache_db::helpers::time::now_secs;
use aurcache_db::packages::{self, SourceData};
use aurcache_db::{dependencies, prelude::Dependencies};
use aurcache_utils::package::delete::package_delete;
use aurcache_utils::package::live_check::{Collect, live_check, package_remove};
use aurcache_utils::package::orphans::{Swept, sweep};
use aurcache_utils::publish::publish_build;
use aurcache_utils::repository::Repository;
use aurcache_utils::snapshot::SnapshotStore;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, Set,
};
use std::time::Duration;

mod common;
use common::{listed, pkg, quiet_logs};

/// A store over a checkout root that holds nothing: these tests are about which
/// rows go, and removing a checkout that was never made is a no-op.
fn store() -> SnapshotStore {
    SnapshotStore::with_checkout_root(std::env::temp_dir().join("aurcache-live-check-no-checkouts"))
}

/// A repository nothing was ever published to.
fn repo() -> Repository {
    Repository::new(tempfile::tempdir().unwrap().keep())
}

async fn package(db: &DatabaseConnection, name: &str, directly_requested: bool) -> i32 {
    packages::ActiveModel {
        name: Set(name.to_string()),
        status: Set(BuildState::Enqueued),
        out_of_date: Set(false),
        upstream_version: Set(None),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur { name: name.into() }),
        directly_requested: Set(directly_requested),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(db)
    .await
    .unwrap()
    .id
    .unwrap()
}

async fn needs(db: &DatabaseConnection, dependent: i32, dependee: i32) {
    dependencies::ActiveModel {
        dependent_id: Set(dependent),
        dependee_id: Set(dependee),
        version_constraint: Set(String::new()),
        ..Default::default()
    }
    .save(db)
    .await
    .unwrap();
}

async fn remaining(db: &DatabaseConnection) -> Vec<String> {
    let mut names: Vec<String> = packages::Entity::find()
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|package| package.name)
        .collect();
    names.sort();
    names
}

/// The ordinary case: removing the requested package takes the chain of
/// dependencies below it, and the links along with them.
#[tokio::test]
async fn removing_a_root_collects_the_chain_under_it() {
    let db = aurcache_db::testing::memory_db().await;
    let root = package(&db, "root", true).await;
    let middle = package(&db, "middle", false).await;
    let leaf = package(&db, "leaf", false).await;
    needs(&db, root, middle).await;
    needs(&db, middle, leaf).await;

    package_remove(&db, &store(), &repo(), root).await.unwrap();

    assert!(remaining(&db).await.is_empty());
    assert_eq!(Dependencies::find().count(&db).await.unwrap(), 0);
}

/// A dependency two packages share outlives the first of them.
#[tokio::test]
async fn a_shared_dependency_waits_for_its_last_dependent() {
    let db = aurcache_db::testing::memory_db().await;
    let first = package(&db, "first", true).await;
    let second = package(&db, "second", true).await;
    let shared = package(&db, "shared", false).await;
    needs(&db, first, shared).await;
    needs(&db, second, shared).await;

    package_remove(&db, &store(), &repo(), first).await.unwrap();
    assert_eq!(remaining(&db).await, ["second", "shared"]);

    package_remove(&db, &store(), &repo(), second)
        .await
        .unwrap();
    assert!(remaining(&db).await.is_empty());
}

/// Two dependencies that need each other keep each other alive under a
/// per-package "does anything depend on me" rule, and used to be left behind
/// with nothing above them. Rare in the AUR, but permanent when it happened.
#[tokio::test]
async fn a_dependency_cycle_is_collected_with_its_root() {
    let db = aurcache_db::testing::memory_db().await;
    let root = package(&db, "root", true).await;
    let left = package(&db, "left", false).await;
    let right = package(&db, "right", false).await;
    needs(&db, root, left).await;
    needs(&db, left, right).await;
    needs(&db, right, left).await;

    package_remove(&db, &store(), &repo(), root).await.unwrap();

    assert!(remaining(&db).await.is_empty());
}

/// A cycle that a requested package still needs stays put: reachability, not
/// "is it in a cycle", is what decides.
#[tokio::test]
async fn a_cycle_something_still_needs_is_kept() {
    let db = aurcache_db::testing::memory_db().await;
    let leaving = package(&db, "leaving", true).await;
    let staying = package(&db, "staying", true).await;
    let left = package(&db, "left", false).await;
    let right = package(&db, "right", false).await;
    needs(&db, leaving, left).await;
    needs(&db, staying, left).await;
    needs(&db, left, right).await;
    needs(&db, right, left).await;

    package_remove(&db, &store(), &repo(), leaving)
        .await
        .unwrap();

    assert_eq!(remaining(&db).await, ["left", "right", "staying"]);
}

/// Nothing outside what the removed package reached is touched, even when it
/// is unreferenced itself — an add that has inserted a package but not yet
/// linked it up is not this removal's to collect.
#[tokio::test]
async fn an_unrelated_unlinked_package_is_left_alone() {
    let db = aurcache_db::testing::memory_db().await;
    let root = package(&db, "root", true).await;
    let dependency = package(&db, "dependency", false).await;
    needs(&db, root, dependency).await;
    package(&db, "in-flight", false).await;

    package_remove(&db, &store(), &repo(), root).await.unwrap();

    assert_eq!(remaining(&db).await, ["in-flight"]);
}

/// The directory the store keeps an AUR source's checkout in.
fn checkout_of(root: &std::path::Path, name: &str) -> std::path::PathBuf {
    root.join(format!("aur_{name}"))
}

/// A removed package's checkout goes with its rows.
#[tokio::test]
async fn a_collected_package_takes_its_checkout() {
    let db = aurcache_db::testing::memory_db().await;
    let checkouts = tempfile::tempdir().unwrap();
    let store = SnapshotStore::with_checkout_root(checkouts.path().to_path_buf());
    let root = package(&db, "root", true).await;
    let dependency = package(&db, "dependency", false).await;
    needs(&db, root, dependency).await;
    for name in ["root", "dependency"] {
        std::fs::create_dir_all(checkout_of(checkouts.path(), name)).unwrap();
    }

    package_remove(&db, &store, &repo(), root).await.unwrap();

    assert!(remaining(&db).await.is_empty());
    for name in ["root", "dependency"] {
        assert!(
            !checkout_of(checkouts.path(), name).exists(),
            "{name}'s checkout outlived it"
        );
    }
}

/// Removing a package something still depends on only stops it being
/// requested: its row, and its checkout, stay.
#[tokio::test]
async fn a_package_still_depended_on_keeps_its_checkout() {
    let db = aurcache_db::testing::memory_db().await;
    let checkouts = tempfile::tempdir().unwrap();
    let store = SnapshotStore::with_checkout_root(checkouts.path().to_path_buf());
    let dependent = package(&db, "dependent", true).await;
    let removed = package(&db, "removed", true).await;
    needs(&db, dependent, removed).await;
    std::fs::create_dir_all(checkout_of(checkouts.path(), "removed")).unwrap();

    package_remove(&db, &store, &repo(), removed).await.unwrap();

    assert_eq!(remaining(&db).await, ["dependent", "removed"]);
    assert!(checkout_of(checkouts.path(), "removed").is_dir());
}

/// The delete itself refuses a package that is directly requested, or that
/// something outside the batch needs, so no caller can take rows, artifacts or
/// checkout out from under a dependent.
#[tokio::test]
async fn deleting_a_package_something_needs_is_refused() {
    let db = aurcache_db::testing::memory_db().await;
    let dependent = package(&db, "dependent", true).await;
    let needed = package(&db, "needed", false).await;
    needs(&db, dependent, needed).await;

    for doomed in [vec![needed], vec![dependent, needed]] {
        let refused = package_delete(&db, &store(), &repo(), &doomed).await;
        assert!(refused.is_err(), "deleted a package that is still needed");
    }
    assert_eq!(remaining(&db).await, ["dependent", "needed"]);
    assert_eq!(Dependencies::find().count(&db).await.unwrap(), 1);

    // Once nothing requests what needs it, they can go together.
    packages::ActiveModel {
        id: Set(dependent),
        directly_requested: Set(false),
        ..Default::default()
    }
    .update(&db)
    .await
    .unwrap();
    package_delete(&db, &store(), &repo(), &[dependent, needed])
        .await
        .unwrap();
    assert!(remaining(&db).await.is_empty());
}

/// What an update re-synced away: its former dependencies are the starting
/// points, and a cycle among them is marked, although every package in it has
/// a dependent. The package being updated is held, even when the cycle leads
/// back to it.
#[tokio::test]
async fn an_update_marks_the_cycle_it_dropped_but_never_itself() {
    let db = aurcache_db::testing::memory_db().await;
    // `mid` is a dependency-only package being updated, its own dependent cut
    // off; `a` and `b` need each other and `b` needs `mid` back.
    let mid = package(&db, "mid", false).await;
    let a = package(&db, "a", false).await;
    let b = package(&db, "b", false).await;
    needs(&db, a, b).await;
    needs(&db, b, a).await;
    needs(&db, b, mid).await;

    live_check(&db, &store(), &repo(), &[a], &[mid], Collect::Delayed)
        .await
        .unwrap();

    assert_eq!(remaining(&db).await, ["a", "b", "mid"]);
    assert!(orphaned_at(&db, a).await.is_some());
    assert!(orphaned_at(&db, b).await.is_some());
    assert_eq!(orphaned_at(&db, mid).await, None);
}

/// The grace every sweep below runs with.
const GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Unix seconds well past [`GRACE`].
fn long_ago() -> i64 {
    now_secs() - 2 * 24 * 60 * 60
}

async fn orphaned_at(db: &DatabaseConnection, id: i32) -> Option<i64> {
    packages::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .expect("the package")
        .orphaned_at
}

/// Mark `id` orphaned since `at`, as an earlier graph change would have.
async fn mark(db: &DatabaseConnection, id: i32, at: i64) {
    packages::ActiveModel {
        id: Set(id),
        orphaned_at: Set(Some(at)),
        ..Default::default()
    }
    .update(db)
    .await
    .unwrap();
}

async fn sweep_with_grace(db: &DatabaseConnection, repo: &Repository) -> Swept {
    sweep(db, &store(), repo, GRACE).await.unwrap()
}

/// Publish version `1.0-1` of package `id`, so that `repo.db` lists it.
async fn publish(db: &DatabaseConnection, repo: &Repository, id: i32, name: &str) {
    quiet_logs();
    let package = packages::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let build = aurcache_db::testing::build(&package)
        .status(BuildState::Publishing)
        .insert(db)
        .await;
    let staging = repo.staging_dir(build.id);
    std::fs::create_dir_all(&staging).unwrap();
    let file = pkg(name, "1.0-1", "x86_64");
    std::fs::write(staging.join(file.filename()), file.bytes()).unwrap();
    publish_build(db, repo, &ActivityLog::discarding(), build.id).await;
}

/// A dependency that a graph change drops is marked, not deleted, and stays
/// in the repository until the sweep finds it orphaned for the whole grace.
#[tokio::test]
async fn a_dropped_dependency_stays_in_the_repository_for_the_grace() {
    let db = aurcache_db::testing::memory_db().await;
    let root_dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(root_dir.path());
    let root = package(&db, "root", true).await;
    let dropped = package(&db, "orphan-kept", false).await;
    needs(&db, root, dropped).await;
    publish(&db, &repo, dropped, "orphan-kept").await;
    assert_eq!(listed(root_dir.path(), "x86_64"), ["orphan-kept-1.0-1"]);
    Dependencies::delete_many().exec(&db).await.unwrap();

    live_check(&db, &store(), &repo, &[dropped], &[], Collect::Delayed)
        .await
        .unwrap();

    assert_eq!(remaining(&db).await, ["orphan-kept", "root"]);
    assert!(orphaned_at(&db, dropped).await.is_some());
    assert_eq!(
        sweep_with_grace(&db, &repo).await,
        Swept::default(),
        "within its grace"
    );
    assert_eq!(listed(root_dir.path(), "x86_64"), ["orphan-kept-1.0-1"]);

    mark(&db, dropped, long_ago()).await;
    let swept = sweep_with_grace(&db, &repo).await;

    assert_eq!(swept.deleted, 1);
    assert_eq!(remaining(&db).await, ["root"]);
    assert!(listed(root_dir.path(), "x86_64").is_empty());
}

/// Marking again keeps the first mark's time: the grace runs from when the
/// package was first dropped.
#[tokio::test]
async fn a_package_dropped_again_keeps_its_first_mark() {
    let db = aurcache_db::testing::memory_db().await;
    let orphan = package(&db, "orphan", false).await;
    mark(&db, orphan, 1000).await;

    live_check(&db, &store(), &repo(), &[orphan], &[], Collect::Delayed)
        .await
        .unwrap();

    assert_eq!(orphaned_at(&db, orphan).await, Some(1000));
}

/// The sweep deletes an orphan whose grace is over and keeps one still in
/// it.
#[tokio::test]
async fn the_sweep_waits_out_the_grace() {
    let db = aurcache_db::testing::memory_db().await;
    let expired = package(&db, "expired", false).await;
    let recent = package(&db, "recent", false).await;
    mark(&db, expired, long_ago()).await;
    mark(&db, recent, now_secs() - 60 * 60).await;

    let swept = sweep_with_grace(&db, &repo()).await;

    assert_eq!(
        swept,
        Swept {
            deleted: 1,
            needed_again: 0
        }
    );
    assert_eq!(remaining(&db).await, ["recent"]);
}

/// An orphan that a requested package reaches again, by a path that did not
/// clear its mark, is kept and no longer marked, however old the mark.
#[tokio::test]
async fn the_sweep_takes_back_what_is_needed_again() {
    let db = aurcache_db::testing::memory_db().await;
    let root = package(&db, "root", true).await;
    let middle = package(&db, "middle", false).await;
    let leaf = package(&db, "leaf", false).await;
    needs(&db, root, middle).await;
    needs(&db, middle, leaf).await;
    mark(&db, leaf, long_ago()).await;

    let swept = sweep_with_grace(&db, &repo()).await;

    assert_eq!(
        swept,
        Swept {
            deleted: 0,
            needed_again: 1
        }
    );
    assert_eq!(remaining(&db).await, ["leaf", "middle", "root"]);
    assert_eq!(orphaned_at(&db, leaf).await, None);
}

/// A chain and a cycle of expired orphans go in one pass: each member is
/// depended on, but only by others going with it.
#[tokio::test]
async fn the_sweep_deletes_a_chain_and_a_cycle_together() {
    let db = aurcache_db::testing::memory_db().await;
    let top = package(&db, "top", false).await;
    let middle = package(&db, "middle", false).await;
    let bottom = package(&db, "bottom", false).await;
    needs(&db, top, middle).await;
    needs(&db, middle, bottom).await;
    let left = package(&db, "left", false).await;
    let right = package(&db, "right", false).await;
    needs(&db, left, right).await;
    needs(&db, right, left).await;
    for id in [top, middle, bottom, left, right] {
        mark(&db, id, long_ago()).await;
    }

    let swept = sweep_with_grace(&db, &repo()).await;

    assert_eq!(swept.deleted, 5);
    assert!(remaining(&db).await.is_empty());
    assert_eq!(Dependencies::find().count(&db).await.unwrap(), 0);
}

/// An orphan still within its grace keeps what it needs, even past its own
/// grace, rather than have the whole deletion refused.
#[tokio::test]
async fn an_orphan_in_its_grace_keeps_what_it_needs() {
    let db = aurcache_db::testing::memory_db().await;
    let recent = package(&db, "recent", false).await;
    let expired = package(&db, "expired", false).await;
    let alone = package(&db, "alone", false).await;
    needs(&db, recent, expired).await;
    mark(&db, recent, now_secs()).await;
    mark(&db, expired, long_ago()).await;
    mark(&db, alone, long_ago()).await;

    let swept = sweep_with_grace(&db, &repo()).await;

    assert_eq!(swept.deleted, 1);
    assert_eq!(remaining(&db).await, ["expired", "recent"]);
}

/// What only orphans need is an orphan too: marked by the sweep, so that it
/// is not left behind, unmarked and unneeded, once they go.
#[tokio::test]
async fn what_only_orphans_need_is_marked() {
    let db = aurcache_db::testing::memory_db().await;
    let orphan = package(&db, "orphan", false).await;
    let unmarked = package(&db, "unmarked", false).await;
    needs(&db, orphan, unmarked).await;
    mark(&db, orphan, long_ago()).await;

    sweep_with_grace(&db, &repo()).await;

    assert_eq!(remaining(&db).await, ["unmarked"]);
    assert!(orphaned_at(&db, unmarked).await.is_some());
}

/// Only marked packages are candidates: an unlinked package with no mark,
/// such as one that an add has inserted but not linked yet, is left alone.
#[tokio::test]
async fn the_sweep_leaves_unmarked_packages_alone() {
    let db = aurcache_db::testing::memory_db().await;
    package(&db, "in-flight", false).await;

    assert_eq!(sweep_with_grace(&db, &repo()).await, Swept::default());
    assert_eq!(remaining(&db).await, ["in-flight"]);
}

/// Removing a package whose dependency an orphan in its grace also needs
/// deletes what nothing else reaches, and marks the shared dependency, which
/// the sweep then takes once the orphan has gone.
#[tokio::test]
async fn removing_a_package_an_orphan_shares_a_dependency_with() {
    let db = aurcache_db::testing::memory_db().await;
    let root = package(&db, "root", true).await;
    let shared = package(&db, "shared", false).await;
    let orphan = package(&db, "orphan", false).await;
    needs(&db, root, shared).await;
    needs(&db, orphan, shared).await;
    mark(&db, orphan, now_secs()).await;

    package_remove(&db, &store(), &repo(), root).await.unwrap();

    assert_eq!(remaining(&db).await, ["orphan", "shared"]);
    assert!(orphaned_at(&db, shared).await.is_some());

    mark(&db, orphan, long_ago()).await;
    assert_eq!(sweep_with_grace(&db, &repo()).await.deleted, 1);
    assert_eq!(remaining(&db).await, ["shared"]);
    sweep(&db, &store(), &repo(), Duration::ZERO).await.unwrap();
    assert!(remaining(&db).await.is_empty());
}

/// Removing a package that an orphan in its grace still needs keeps it, and
/// marks it from the removal: the sweep deletes it once its own grace is over.
#[tokio::test]
async fn removing_a_package_an_orphan_needs_marks_it() {
    let db = aurcache_db::testing::memory_db().await;
    let removed = package(&db, "removed", true).await;
    let orphan = package(&db, "orphan", false).await;
    needs(&db, orphan, removed).await;
    mark(&db, orphan, now_secs()).await;

    package_remove(&db, &store(), &repo(), removed)
        .await
        .unwrap();

    assert_eq!(remaining(&db).await, ["orphan", "removed"]);
    assert!(orphaned_at(&db, removed).await.is_some());
}

/// Removing a package that an unmarked package nothing needs still depends on,
/// such as a leaked cycle, is refused, as a removal that something still
/// needs is, rather than reported done while the package stays.
#[tokio::test]
async fn removing_a_package_a_leak_needs_is_refused() {
    let db = aurcache_db::testing::memory_db().await;
    let removed = package(&db, "removed", true).await;
    let leak1 = package(&db, "leak1", false).await;
    let leak2 = package(&db, "leak2", false).await;
    needs(&db, leak1, leak2).await;
    needs(&db, leak2, leak1).await;
    needs(&db, leak1, removed).await;

    let refused = package_remove(&db, &store(), &repo(), removed).await;

    assert!(refused.is_err(), "reported a removal that did not happen");
    assert_eq!(remaining(&db).await, ["leak1", "leak2", "removed"]);
}

/// Removing an orphan deletes it at once: the grace is for what a graph
/// change dropped, not for what someone asked to go.
#[tokio::test]
async fn removing_an_orphan_deletes_it_at_once() {
    let db = aurcache_db::testing::memory_db().await;
    let orphan = package(&db, "orphan", false).await;
    let dependency = package(&db, "dependency", false).await;
    needs(&db, orphan, dependency).await;
    mark(&db, orphan, now_secs()).await;
    mark(&db, dependency, now_secs()).await;

    package_remove(&db, &store(), &repo(), orphan)
        .await
        .unwrap();

    assert!(remaining(&db).await.is_empty());
}

/// A removal whose delete fails leaves what it would have deleted marked, so
/// the sweep deletes it once the database lets it.
#[tokio::test]
async fn a_failed_removal_leaves_its_packages_to_the_sweep() {
    let db = aurcache_db::testing::memory_db().await;
    let removed = package(&db, "removed", true).await;
    let dependency = package(&db, "dependency", false).await;
    needs(&db, removed, dependency).await;
    // Fails every package delete, as an error inside the transaction would.
    db.execute_unprepared(
        "CREATE TRIGGER refuse BEFORE DELETE ON packages \
         BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
    )
    .await
    .unwrap();

    let failed = package_remove(&db, &store(), &repo(), removed).await;

    assert!(failed.is_err(), "the trigger refuses the delete");
    assert!(orphaned_at(&db, removed).await.is_some());
    assert!(orphaned_at(&db, dependency).await.is_some());
    db.execute_unprepared("DROP TRIGGER refuse").await.unwrap();
    sweep(&db, &store(), &repo(), Duration::ZERO).await.unwrap();
    assert!(remaining(&db).await.is_empty());
}

/// Linking an orphan again takes back what it needs as well, even when the
/// change that linked it dropped nothing.
#[tokio::test]
async fn taking_back_an_orphan_takes_back_its_dependencies() {
    let db = aurcache_db::testing::memory_db().await;
    let root = package(&db, "root", true).await;
    let orphan = package(&db, "orphan", false).await;
    let dependency = package(&db, "dependency", false).await;
    needs(&db, orphan, dependency).await;
    mark(&db, orphan, 1000).await;
    mark(&db, dependency, 1000).await;
    needs(&db, root, orphan).await;

    // What an update of `root` that dropped nothing runs.
    live_check(&db, &store(), &repo(), &[], &[root], Collect::Delayed)
        .await
        .unwrap();

    assert_eq!(orphaned_at(&db, orphan).await, None);
    assert_eq!(orphaned_at(&db, dependency).await, None);
}

/// Each package that the sweep deletes is a `PackageDeleted` entry in the
/// activity log.
#[tokio::test]
async fn the_sweep_logs_what_it_deletes() {
    let db = aurcache_db::testing::memory_db().await;
    let writer = aurcache_activitylog::activity_utils::spawn(db.clone());
    let repo = repo().with_log(writer.log);
    let orphan = package(&db, "orphan", false).await;
    mark(&db, orphan, long_ago()).await;

    sweep_with_grace(&db, &repo).await;
    // With the last handle gone, the writer drains and ends.
    drop(repo);
    writer.task.await.unwrap();

    let entries: Vec<String> = aurcache_db::prelude::Logs::find()
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind == "package.deleted")
        .map(|entry| entry.message)
        .collect();
    assert_eq!(entries, ["deleted package orphan"]);
}

/// The sweep's delete refuses a package that was requested or linked after
/// the sweep read the graph, as an add can do while the delete waits for the
/// repository lock: the next pass decides again.
#[tokio::test]
async fn the_sweeps_delete_refuses_what_is_needed_since() {
    let db = aurcache_db::testing::memory_db().await;
    let requested = package(&db, "requested", true).await;
    mark(&db, requested, long_ago()).await;
    let linked = package(&db, "linked", false).await;
    mark(&db, linked, long_ago()).await;
    let dependent = package(&db, "dependent", true).await;
    needs(&db, dependent, linked).await;
    let orphan = package(&db, "orphan", false).await;
    mark(&db, orphan, long_ago()).await;

    for needed in [requested, linked] {
        let refused = package_delete(&db, &store(), &repo(), &[needed, orphan]).await;
        assert!(refused.is_err(), "deleted a package that is needed again");
    }
    assert_eq!(
        remaining(&db).await,
        ["dependent", "linked", "orphan", "requested"]
    );

    package_delete(&db, &store(), &repo(), &[orphan])
        .await
        .unwrap();
    assert_eq!(remaining(&db).await, ["dependent", "linked", "requested"]);
}
