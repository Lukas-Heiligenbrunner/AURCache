use crate::package::add::insert_dependency;
use crate::package::edges::{Declaration, resolve_edges};
use crate::package::error::PackageError;
use crate::package::live_check::{Collect, live_check};
use crate::package::source_facts::{
    SourceFacts, configuration_changed, lock_unchanged, pkg_deps, record_source_names,
};
use crate::services::Services;
use crate::vcs_check::{SourcesMoved, resolve_vcs_commits, vcs_sources_moved};
use anyhow::{Context, anyhow};
use async_recursion::async_recursion;
use aurcache_activitylog::events::{Event, QueueCause, RefreshTarget};
use aurcache_common::build_deps::Install;
use aurcache_common::build_state::BuildState;
use aurcache_common::build_state::BuildTrigger;
use aurcache_db::helpers::build_enqueue::{
    EnqueueBuildResult, Pending, Queued, enqueue_build_if_missing, promote_waiting_build,
};
use aurcache_db::prelude::{Dependencies, PackageVcsSources, Packages};
use aurcache_db::{dependencies, package_vcs_sources, packages};
use aurcache_deps::PkgDeps;
use pacman_mirrors::platforms::Platform;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Set,
};
use std::collections::{HashMap, HashSet};
use tracing::{info, warn};

/// The packages `pkg_id` depends on directly, as its edges stand now.
///
/// Read before its graph is re-synced: those are what a re-sync can orphan,
/// and [`live_check`](crate::package::live_check::live_check) collects what
/// they reach once the new edges are in.
async fn direct_dependees(db: &DatabaseConnection, pkg_id: i32) -> anyhow::Result<Vec<i32>> {
    Ok(Dependencies::find()
        .select_only()
        .column(dependencies::Column::DependeeId)
        .filter(dependencies::Column::DependentId.eq(pkg_id))
        .into_tuple::<i32>()
        .all(db)
        .await?)
}

/// Mark what a re-sync of `pkg_id` left unneeded as orphaned: what its former
/// direct dependencies reach that no requested package needs, keeping `pkg_id`
/// itself, which is mid-update.
async fn mark_dropped(services: &Services, pkg_id: i32, former: &[i32]) -> anyhow::Result<()> {
    live_check(
        &services.db,
        &services.store,
        &services.repo,
        former,
        &[pkg_id],
        Collect::Delayed,
    )
    .await
}

/// Whether the auto-updater rebuilds an out-of-date package whose last build
/// is in `status`: only one that succeeded. A package whose build is failing
/// stays flagged for a human rather than being retried in a loop.
#[must_use]
pub fn auto_updates(status: BuildState) -> bool {
    status == BuildState::Successful
}

/// Whether anything runs [`package_update_all_outdated`] on its own: the
/// version checker's immediate rebuild (`BUILD_ON_NEW_VERSION`), or the
/// auto-update schedule.
///
/// Both are read globally, never per package, because that is how both jobs
/// read them. Whether the schedule itself parses is not checked here: an
/// invalid one surfaces as a `ScheduleInvalid` warning of its own.
pub async fn auto_update_enabled(db: &DatabaseConnection) -> anyhow::Result<bool> {
    let (build_on_new_version, schedule) = tokio::try_join!(
        crate::settings::get(db, crate::settings::key::BUILD_ON_NEW_VERSION, None),
        crate::settings::get(db, crate::settings::key::AUTO_UPDATE_SCHEDULE, None),
    )?;
    Ok(build_on_new_version.value
        || schedule
            .value
            .as_deref()
            .is_some_and(|expr| !aurcache_common::schedule::is_off(expr)))
}

/// Update every package currently marked as outdated, except orphans.
///
/// Only the ones [`auto_updates`] picks are retriggered. Returns the build IDs
/// enqueued across all updated packages.
///
/// Updates of packages with VCS sources run with [`Rebuild::Always`], and only
/// those. A VCS package is flagged when an upstream commit moved without its
/// PKGBUILD's version changing, and [`Rebuild::Never`] would refuse exactly
/// that case as "already up to date" -- the version is only computed by
/// `pkgver()` at build time.
///
/// Anything else runs with [`Rebuild::Never`], because for it the same version
/// means nothing new to build. Every update refreshes the source snapshot
/// first and fails loudly when the refresh fails, so a rebuild can no longer
/// build a stale version whose success would clear the flag -- the failure
/// keeps it flagged until the source catches up.
pub async fn package_update_all_outdated(services: &Services) -> anyhow::Result<Vec<i32>> {
    let db = &services.db;
    // An orphan is not updated while it waits to be deleted. Once something
    // needs it again its mark is cleared, and it is updated like any other.
    let pkg_models: Vec<packages::Model> = Packages::find()
        .filter(packages::Column::OutOfDate.eq(true))
        .filter(packages::Column::OrphanedAt.is_null())
        .order_by_asc(packages::Column::Name)
        .all(db)
        .await?;
    let activity_log = &services.activity;

    // Which outdated packages track a VCS source, in one query rather than a
    // round trip per package for a flag that only decides
    // whether to rebuild.
    let vcs_tracked: std::collections::HashSet<i32> = match PackageVcsSources::find()
        .select_only()
        .column(package_vcs_sources::Column::PackageId)
        .filter(package_vcs_sources::Column::PackageId.is_in(pkg_models.iter().map(|pkg| pkg.id)))
        .into_tuple()
        .all(db)
        .await
    {
        Ok(ids) => ids.into_iter().collect(),
        Err(e) => {
            warn!(
                "Auto update could not list VCS-tracked packages, treating all as untracked: {e}"
            );
            std::collections::HashSet::new()
        }
    };

    let mut ids_total = vec![];
    // One package's failure must not starve the rest. A sourceinfo that no
    // longer applies after an upstream bump, a dependency that cannot be
    // fetched, or a resolution that comes apart mid-way all fail this update;
    // stopping the pass there would skip every package after it, every round,
    // while the offender stayed out of date. Each package is handled on its
    // own and moves on.
    for listed in pkg_models {
        // Read the row again: an edit during the pass would otherwise make
        // the update refuse a row that this pass read minutes ago. A build
        // published during the pass clears the flag, and an update earlier in
        // the pass can orphan it: either way the row is skipped.
        let fresh = Packages::find_by_id(listed.id)
            .filter(packages::Column::OutOfDate.eq(true))
            .filter(packages::Column::OrphanedAt.is_null())
            .one(db)
            .await;
        let pkg = match fresh {
            Ok(Some(pkg)) => pkg,
            Ok(None) => continue,
            Err(e) => {
                activity_log.emit(Event::UpdateSkipped {
                    pkg: listed.name.into(),
                    error: e.to_string(),
                });
                continue;
            }
        };
        if !auto_updates(pkg.status) {
            info!(
                "Package auto update was not triggered for package {} because of prev. build status: {}",
                pkg.name,
                pkg.status.label()
            );
            continue;
        }
        let package_name = pkg.name.clone();
        // A VCS package's version does not change until it is built, so the
        // "already up to date" check would refuse it: the flag gets it past
        // that check. It is still an update -- a new version is being
        // attempted -- and the log entry calls it one.
        let rebuild = if vcs_tracked.contains(&pkg.id) {
            Rebuild::Always
        } else {
            Rebuild::Never
        };
        match package_update(services, pkg, rebuild, BuildTrigger::AutoUpdate).await {
            Ok(Update::Queued(results)) => {
                // No actor: the auto-updater is the server acting on its own,
                // which is what an entry without a user already says.
                activity_log.emit(queued(&package_name, QueueCause::Update, &results));
                ids_total.extend(
                    results
                        .into_iter()
                        .filter(|r| r.dispatch == Dispatch::Enqueued)
                        .map(|r| r.build_id),
                );
            }
            // Flagged, yet already built: the same skip as before, though
            // nothing failed.
            Ok(Update::UpToDate(up_to_date)) => activity_log.emit(Event::UpdateSkipped {
                pkg: package_name.into(),
                error: up_to_date.to_string(),
            }),
            Err(e) => activity_log.emit(Event::UpdateSkipped {
                pkg: package_name.into(),
                error: e.to_string(),
            }),
        }
    }
    Ok(ids_total)
}

/// What [`package_update`] did.
#[derive(Debug)]
pub enum Update {
    /// Builds queued, promoted or left waiting on dependencies: one per
    /// platform that needed one. Empty for a package this update already
    /// visited through another path.
    Queued(Vec<PlatformUpdateResult>),
    /// Nothing to build: every configured platform has the current version.
    UpToDate(UpToDate),
}

impl Update {
    /// The builds it queued; none when it was already up to date.
    #[must_use]
    pub fn builds(self) -> Vec<PlatformUpdateResult> {
        match self {
            Self::Queued(results) => results,
            Self::UpToDate(_) => Vec::new(),
        }
    }
}

/// The version every configured platform already has built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpToDate {
    pub version: String,
}

impl std::fmt::Display for UpToDate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Latest build is already up to date on every configured platform (version {})",
            self.version
        )
    }
}

/// Whether an update builds a version that is already built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rebuild {
    /// Build only on the platforms that lack the current version, and refuse
    /// when none does.
    Never,
    /// Build it again anyway: a rebuild, or a retry.
    Always,
}

/// Queue a build of `pkg_model`'s current upstream version on every platform
/// it is configured for, with any dependency rebuilds that needs.
///
/// Nothing is queued when the version is already built, unless `rebuild` says
/// otherwise. `trigger` is recorded on each build row -- and on the rows of
/// any dependency rebuilt along the way, which is part of the same request.
///
/// Queued builds come one per configured platform: the build that was queued
/// or promoted, or left waiting on dependencies.
pub async fn package_update(
    services: &Services,
    pkg_model: packages::Model,
    rebuild: Rebuild,
    trigger: BuildTrigger,
) -> Result<Update, PackageError> {
    let mut visited = HashSet::new();
    Ok(package_update_inner(services, pkg_model, rebuild, trigger, &mut visited).await?)
}

/// Recompute and persist a package's dependency graph from its current
/// (possibly patched) source, without checking versions or enqueuing builds.
///
/// A patch edit can change the declared dependencies without necessarily
/// bumping `pkgver`/`pkgrel`, so the dependency graph needs to be kept in
/// sync independently of the regular version-triggered update flow. Existing
/// queued builds are reconciled with the new edges; no new parent builds are created.
pub async fn package_resync_dependencies(
    services: &Services,
    pkg_model: &packages::Model,
) -> anyhow::Result<()> {
    let former = direct_dependees(&services.db, pkg_model.id).await?;
    resync_graph(services, pkg_model).await?;

    // The dependency change may have made some previously-required
    // dependency-only packages no longer needed.
    mark_dropped(services, pkg_model.id, &former).await
}

/// Recompute and persist a package's dependency edges from its current source,
/// adding missing dependencies, removing stale edges and reconciling queued builds.
///
/// The names it builds and provides are recorded from the same source: a
/// build is published only if its packages are among those names, and a
/// package from 0.5.0 has none recorded until this runs.
pub(crate) async fn resync_graph(
    services: &Services,
    pkg_model: &packages::Model,
) -> anyhow::Result<()> {
    let SourceFacts { deps, .. } = pkg_deps(
        &services.store,
        &pkg_model.source_data,
        pkg_model.patch.as_deref(),
        &pkg_model.platforms,
    )
    .await?;
    record_source_names(&services.db, pkg_model, &deps).await?;
    sync_dependency_graph(services, pkg_model, &deps).await?;
    Ok(())
}

/// Recursively update a package and its dependencies, enqueuing builds for ready platforms.
#[allow(clippy::double_must_use)]
#[async_recursion]
async fn package_update_inner(
    services: &Services,
    pkg_model: packages::Model,
    rebuild: Rebuild,
    trigger: BuildTrigger,
    visited: &mut HashSet<i32>,
) -> anyhow::Result<Update> {
    if !visited.insert(pkg_model.id) {
        return Ok(Update::Queued(Vec::new()));
    }

    // The cached source snapshot is only refreshed by the periodic version
    // check, so a PKGBUILD bumped upstream after the last check (a pkgrel-only
    // fix, say) would rebuild stale, and nothing about the build would say so.
    // Refresh first, so every update -- a rebuild or not -- resolves what
    // upstream has now. A refresh failure fails the update
    // rather than building stale: for the auto-updater that is a visible skip
    // retried next pass, and for an operator it names the real problem.
    if let Err(e) = services.store.refresh(&pkg_model.source_data).await {
        services.activity.emit(Event::SourceRefreshFailed {
            pkg: pkg_model.name.as_str().into(),
            target: RefreshTarget::Snapshot,
            error: format!("{e:#}"),
        });
        return Err(e.context("Could not refresh sources, not building from a stale snapshot"));
    }

    let SourceFacts { sourceinfo, deps } = pkg_deps(
        &services.store,
        &pkg_model.source_data,
        pkg_model.patch.as_deref(),
        &pkg_model.platforms,
    )
    .await?;
    let pkgbuild = services
        .store
        .pkgbuild(&pkg_model.source_data, pkg_model.patch.as_deref())
        .await
        .context("Failed to read the PKGBUILD")?;
    let upstream_version = sourceinfo.base.version.to_string();
    // First, so that a source whose names are refused changes nothing else.
    record_source_names(&services.db, &pkg_model, &deps).await?;

    let former = direct_dependees(&services.db, pkg_model.id).await?;
    let graph = sync_dependency_graph(services, &pkg_model, &deps).await?;

    // With the update, it's possible some dependencies are no longer needed.
    mark_dropped(services, pkg_model.id, &former).await?;
    update_unbuilt(services, &graph, trigger, visited, &pkg_model.name).await?;

    let queued_commits = resolve_vcs_commits(&sourceinfo, &pkgbuild).await;
    let mut requested = pkg_model.clone();
    if rebuild == Rebuild::Never {
        let mut needed = Vec::new();
        for &platform in pkg_model.platforms.as_slice() {
            let moved =
                vcs_sources_moved(&services.db, pkg_model.id, platform, &queued_commits).await?;
            let current = match moved {
                SourcesMoved::Unchanged => true,
                SourcesMoved::Moved => false,
                SourcesMoved::Unknown => {
                    aurcache_db::helpers::builds::latest_successful_version(
                        &services.db,
                        pkg_model.id,
                        Some(platform),
                    )
                    .await?
                    .as_deref()
                        == Some(upstream_version.as_str())
                }
            };
            if !current {
                needed.push(platform);
            }
        }
        if needed.is_empty() {
            return Ok(Update::UpToDate(UpToDate {
                version: upstream_version,
            }));
        }
        requested.platforms = aurcache_db::lists::Platforms::new(needed);
    }

    let platform_results = enqueue_platform_builds(
        services,
        BuildRequest {
            pkg_model: &requested,
            version: &upstream_version,
            graph: &graph,
            trigger,
        },
        visited,
    )
    .await?;

    // What these builds are being made from, recorded against each of them, so
    // the next version check compares upstream with what was built rather than
    // with whatever it last happened to look at. Queue time rather than build
    // time: recording the earlier commit errs toward one redundant rebuild
    // rather than a missed one, and a worker that reports what it actually
    // used overwrites this. Best-effort: an unrecorded build reads as unknown
    // later, which costs a redundant rebuild, where failing here would cost
    // the build.
    if !queued_commits.is_empty() {
        for result in &platform_results {
            if let Err(e) = aurcache_db::helpers::builds::record_build_vcs_sources(
                &services.db,
                result.build_id,
                &queued_commits,
            )
            .await
            {
                services.activity.emit(Event::BuildRecordFailed {
                    build: aurcache_common::api::log::BuildRef {
                        pkgbase: pkg_model.name.clone(),
                        number: result.build_number,
                    },
                    what: "queued VCS sources".to_string(),
                    error: e.to_string(),
                });
            }
        }
    }

    // The status is not written here: queueing the builds above brought it in
    // line with them.
    packages::ActiveModel {
        id: Set(pkg_model.id),
        upstream_version: Set(Some(upstream_version.clone())),
        ..Default::default()
    }
    .update(&services.db)
    .await?;

    Ok(Update::Queued(platform_results))
}

/// A single dependency of the package being updated, with its merged bounds
/// (several when a range was declared).
struct DepInfo {
    constraint: Vec<crate::constraint::Constraint>,
    package: packages::Model,
}

/// Resolve dependency constraints, ensure all dependees exist in the DB,
/// and sync the dependency rows.
///
/// Reconcile pending builds with the new edges in the same transaction.
/// Returns the dependencies, keyed by dependee pkgbase.
///
/// `deps` must come from a parse of `pkg_model`. Return an error if
/// [`lock_unchanged`] refuses `pkg_model`.
async fn sync_dependency_graph(
    services: &Services,
    pkg_model: &packages::Model,
    deps: &PkgDeps,
) -> anyhow::Result<HashMap<String, DepInfo>> {
    let graph = prepare_graph(services, pkg_model, deps).await?;
    let txn = aurcache_db::helpers::txn::begin_write(&services.db).await?;
    // Lock the package first, as an edit and a delete do. A demotion can then
    // deadlock with a claim, which locks the build first, but both retry.
    lock_unchanged(&txn, pkg_model).await?;
    sync_dependency_rows(&txn, pkg_model.id, &graph).await?;
    let unblocked = crate::worker_complete::resync_pending_builds(&txn, pkg_model.id).await?;
    txn.commit().await?;
    announce_unblocked(services, &unblocked).await;
    Ok(graph)
}

/// A package's resolved dependencies, keyed by dependee pkgbase, every
/// dependee's row in the database by then.
async fn prepare_graph(
    services: &Services,
    package: &packages::Model,
    deps: &PkgDeps,
) -> anyhow::Result<HashMap<String, DepInfo>> {
    let edges = resolve_dependency_edges(services, package, deps).await?;
    ensure_missing_dependency_packages(services, package, &edges).await?;
    let mut packages = fetch_dep_packages_map(&services.db, &edges).await?;
    edges
        .into_iter()
        .map(|(pkgbase, constraint)| {
            let package = packages.remove(&pkgbase).ok_or_else(|| {
                anyhow!("a dependency disappeared during resolution; retry the update")
            })?;
            Ok((
                pkgbase,
                DepInfo {
                    constraint,
                    package,
                },
            ))
        })
        .collect()
}

pub(crate) async fn announce_unblocked(services: &Services, ids: &[i32]) {
    match aurcache_db::helpers::builds::build_refs(&services.db, ids).await {
        Ok(builds) => {
            for build in builds {
                services
                    .activity
                    .emit(Event::BuildUnblocked { build, by: None });
            }
        }
        Err(error) => warn!("could not describe unblocked builds: {error}"),
    }
}

/// Resolve an edit before committing its configuration, edges and queue state.
/// Source fetching and dependency insertion happen before the write transaction.
/// Updating the dependencies that have no build and marking orphans are best
/// effort after commit; they must not report a saved edit as failed.
pub async fn edit_package(
    services: &Services,
    original: &packages::Model,
    proposed: &packages::Model,
) -> anyhow::Result<()> {
    let graph_changed = original.patch != proposed.patch
        || original.platforms != proposed.platforms
        || Install::of(original.build_flags.as_slice()).checks()
            != Install::of(proposed.build_flags.as_slice()).checks();
    let former = direct_dependees(&services.db, original.id).await?;
    let graph = if graph_changed {
        let SourceFacts { deps, .. } = pkg_deps(
            &services.store,
            &proposed.source_data,
            proposed.patch.as_deref(),
            &proposed.platforms,
        )
        .await?;
        Some(prepare_graph(services, proposed, &deps).await?)
    } else {
        None
    };
    let txn = aurcache_db::helpers::txn::begin_write(&services.db).await?;
    let current = lock_unchanged(&txn, original).await?;
    // This writes all the flags, so it must not overwrite another edit of them.
    if current.build_flags != original.build_flags {
        return Err(configuration_changed(&original.name));
    }
    packages::ActiveModel {
        id: Set(original.id),
        patch: Set(proposed.patch.clone()),
        platforms: Set(proposed.platforms.clone()),
        build_flags: Set(proposed.build_flags.clone()),
        ..Default::default()
    }
    .update(&txn)
    .await?;
    let mut unblocked = Vec::new();
    if let Some(graph) = &graph {
        sync_dependency_rows(&txn, original.id, graph).await?;
        unblocked = crate::worker_complete::resync_pending_builds(&txn, original.id).await?;
    }
    aurcache_db::helpers::builds::refresh_package_status(&txn, original.id).await?;
    txn.commit().await?;
    announce_unblocked(services, &unblocked).await;
    if let Some(graph) = &graph
        && let Err(error) = update_unbuilt(
            services,
            graph,
            BuildTrigger::User,
            // The edited package queues no build here, even through a cycle.
            &mut HashSet::from([original.id]),
            &proposed.name,
        )
        .await
    {
        warn!("package edit saved, but not all of its unbuilt dependencies were queued: {error:#}");
    }
    if graph_changed && let Err(error) = mark_dropped(services, original.id, &former).await {
        warn!("package edit saved, but what it dropped was not marked orphaned: {error:#}");
    }
    Ok(())
}

/// The dependency edges `pkg_model` should have, keyed by dependee pkgbase.
///
/// See [`resolve_edges`], which the add path plans its rows from too.
async fn resolve_dependency_edges(
    services: &Services,
    pkg_model: &packages::Model,
    deps: &PkgDeps,
) -> anyhow::Result<HashMap<String, Vec<crate::constraint::Constraint>>> {
    let declared = crate::constraint::DependencySet::of(deps, &pkg_model.build_flags)?;
    // One package, one resolution, so the snapshot lives no longer than this
    // call.
    let tracked =
        crate::package::dependency_resolution::TrackedPackages::load(&services.db).await?;
    let edges = resolve_edges(
        &services.client,
        &tracked,
        &Declaration {
            pkgbase: &pkg_model.name,
            deps: &declared,
            pkgnames: &deps.pkgnames,
            provides: &deps.provides,
        },
        &[],
        &current_dependee_names(&services.db, pkg_model.id).await?,
        Some(&services.activity),
    )
    .await?;
    Ok(edges
        .into_iter()
        .map(|edge| (edge.pkgbase, edge.bounds))
        .collect())
}

/// The package bases this package already depends on.
///
/// Handed back to resolution as a preference, which is what lets a dependency
/// someone repointed by hand persist. Every edge is recomputed from the
/// declared names on each update, so a provider that beat the ranking once
/// would otherwise be replaced by the ranking's own pick the next time round.
/// Being the existing edge is only a tie-break among the packages that
/// genuinely satisfy the name: one that stops providing it is dropped like any
/// other, and the official repositories are still asked first.
async fn current_dependee_names(
    db: &DatabaseConnection,
    dependent_id: i32,
) -> anyhow::Result<HashSet<String>> {
    let dependee_ids = direct_dependees(db, dependent_id).await?;
    if dependee_ids.is_empty() {
        return Ok(HashSet::new());
    }

    Ok(Packages::find()
        .filter(packages::Column::Id.is_in(dependee_ids))
        .select_only()
        .column(packages::Column::Name)
        .into_tuple::<String>()
        .all(db)
        .await?
        .into_iter()
        .collect())
}

/// Ensure all resolved dependency packages exist in the database,
/// adding them via the AUR if missing.
async fn ensure_missing_dependency_packages(
    services: &Services,
    pkg_model: &packages::Model,
    dep_constraints_by_pkgbase: &HashMap<String, Vec<crate::constraint::Constraint>>,
) -> anyhow::Result<()> {
    // The packages already tracked, in one query — not one probe per
    // declared dependency. Nothing declared means nothing to look up (`IN ()`
    // is not valid SQL everywhere).
    if dep_constraints_by_pkgbase.is_empty() {
        return Ok(());
    }
    let tracked: HashSet<String> = Packages::find()
        .select_only()
        .column(packages::Column::Name)
        .filter(packages::Column::Name.is_in(dep_constraints_by_pkgbase.keys().map(String::as_str)))
        .into_tuple::<String>()
        .all(&services.db)
        .await?
        .into_iter()
        .collect();
    for dep_pkgbase in dep_constraints_by_pkgbase.keys() {
        if !tracked.contains(dep_pkgbase) {
            insert_dependency(services, pkg_model, dep_pkgbase).await?;
        }
    }
    Ok(())
}

/// Fetch a name→model map of all dependency packages from the database.
async fn fetch_dep_packages_map(
    db: &DatabaseConnection,
    dep_constraints_by_pkgbase: &HashMap<String, Vec<crate::constraint::Constraint>>,
) -> anyhow::Result<HashMap<String, packages::Model>> {
    if dep_constraints_by_pkgbase.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(Packages::find()
        .filter(packages::Column::Name.is_in(dep_constraints_by_pkgbase.keys().cloned()))
        .all(db)
        .await?
        .into_iter()
        .map(|pkg| (pkg.name.clone(), pkg))
        .collect())
}

/// Insert, update, or remove dependency rows to match the current constraint set.
async fn sync_dependency_rows<C: ConnectionTrait>(
    db: &C,
    dependent_id: i32,
    graph: &HashMap<String, DepInfo>,
) -> anyhow::Result<()> {
    let desired_dependee_ids: HashSet<i32> = graph.values().map(|dep| dep.package.id).collect();

    // Loaded once and shared by both passes below: the rows the upsert pass
    // needs are already here, so re-querying each edge is pure overhead.
    let existing: HashMap<i32, dependencies::Model> = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(dependent_id))
        .all(db)
        .await?
        .into_iter()
        .map(|row| (row.dependee_id, row))
        .collect();

    let stale: Vec<i32> = existing
        .keys()
        .filter(|id| !desired_dependee_ids.contains(id))
        .copied()
        .collect();
    if !stale.is_empty() {
        Dependencies::delete_many()
            .filter(dependencies::Column::DependentId.eq(dependent_id))
            .filter(dependencies::Column::DependeeId.is_in(stale))
            .exec(db)
            .await?;
    }

    for DepInfo {
        constraint,
        package: dep_pkg,
    } in graph.values()
    {
        let serialized = crate::constraint::join_constraints(constraint);

        if let Some(edge) = existing.get(&dep_pkg.id) {
            let mut active: dependencies::ActiveModel = edge.clone().into();
            active.version_constraint = Set(serialized.clone());
            active.save(db).await?;
        } else {
            dependencies::ActiveModel {
                dependent_id: Set(dependent_id),
                dependee_id: Set(dep_pkg.id),
                version_constraint: Set(serialized),
                ..Default::default()
            }
            .save(db)
            .await?;
        }
    }

    Ok(())
}

/// Queue missing dependency builds and choose the dependent's initial queue state.
///
/// Every dependency not yet satisfied gets a build of its own if it has none
/// pending, so it will be available when the dependent starts -- all of them,
/// not only the first: the dependent is promoted once *every* dependency is
/// satisfied, so one left without a build would hold it back for ever.
/// Packages whose last build failed are never auto-retriggered — the user has
/// to retry those explicitly.
async fn prepare_dependencies_for_platform(
    services: &Services,
    platform: Platform,
    graph: &HashMap<String, DepInfo>,
    trigger: BuildTrigger,
    visited: &mut HashSet<i32>,
    needed_by: &str,
) -> anyhow::Result<Pending> {
    let mut pending = Pending::Enqueued;
    for dep_info in graph.values() {
        // The same check the builder makes when this dependency's build
        // lands, against the constraint as the edge stores it.
        if aurcache_db::helpers::builds::dependency_satisfied(
            &services.db,
            dep_info.package.id,
            platform,
            &crate::constraint::join_constraints(&dep_info.constraint),
        )
        .await?
        {
            continue;
        }
        pending = Pending::WaitingForDeps;

        let has_pending_build = aurcache_db::helpers::builds::pending_build(
            &services.db,
            dep_info.package.id,
            platform,
        )
        .await?
        .is_some();

        // A dependency whose last build failed is not auto-retried.
        if !has_pending_build && dep_info.package.status != BuildState::Failed {
            update_dependency(services, &dep_info.package, trigger, visited, needed_by).await?;
        }
    }

    Ok(pending)
}

/// Update `dep`, which `needed_by` depends on: build it on every platform, and
/// whatever it needs first.
async fn update_dependency(
    services: &Services,
    dep: &packages::Model,
    trigger: BuildTrigger,
    visited: &mut HashSet<i32>,
    needed_by: &str,
) -> anyhow::Result<()> {
    // Read the row again: the updates of its siblings can take minutes, and an
    // edit in that time would otherwise make this update refuse.
    let dep = Packages::find_by_id(dep.id)
        .one(&services.db)
        .await?
        .ok_or_else(|| anyhow!("dependency {} no longer exists", dep.name))?;
    let results = package_update_inner(services, dep.clone(), Rebuild::Always, trigger, visited)
        .await?
        .builds();
    if !results.is_empty() {
        services
            .activity
            .emit(queued(&dep.name, QueueCause::Dependency, &results).needed_by(needed_by));
    }
    Ok(())
}

/// Update each dependency in `graph` that has no build at all, such as one
/// that resolution inserted as rows only. The readiness check builds a
/// dependency only for a build of the parent, so nothing else queues its first
/// build when the parent queues none. Each update reaches the dependency's own
/// dependencies. A dependency marked failed is left alone, as the readiness
/// check leaves it: its status outlives a failed build deleted by hand.
async fn update_unbuilt(
    services: &Services,
    graph: &HashMap<String, DepInfo>,
    trigger: BuildTrigger,
    visited: &mut HashSet<i32>,
    needed_by: &str,
) -> anyhow::Result<()> {
    let ids: Vec<i32> = graph.values().map(|dep| dep.package.id).collect();
    let built = aurcache_db::helpers::builds::packages_with_builds(&services.db, &ids).await?;
    for dep in graph.values() {
        if built.contains(&dep.package.id) || dep.package.status == BuildState::Failed {
            continue;
        }
        update_dependency(services, &dep.package, trigger, visited, needed_by).await?;
    }
    Ok(())
}

/// What to build and its resolved dependency graph.
struct BuildRequest<'a> {
    pkg_model: &'a packages::Model,
    version: &'a str,
    graph: &'a HashMap<String, DepInfo>,
    trigger: BuildTrigger,
}

/// Outcome of triggering an update for a single platform of a package.
#[derive(Debug, Clone)]
pub struct PlatformUpdateResult {
    pub platform: Platform,
    /// The build row created/reused for this platform. Present regardless of
    /// whether the build was actually dispatched or is still waiting on a
    /// dependency rebuild.
    pub build_id: i32,
    /// The same build's public number within its package. Callers that report
    /// back to a user want this rather than `build_id`, which is internal.
    pub build_number: i32,
    /// Where this call left it.
    pub dispatch: Dispatch,
    /// The version the build is of.
    pub version: String,
}

/// Where a platform's update left its build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// Queued for a worker by this call: inserted, or promoted from waiting.
    Enqueued,
    /// A build was already pending, and is left as it was.
    AlreadyPending,
    /// Queued to wait for a dependency that is being rebuilt first.
    WaitingForDeps,
}

impl From<Queued> for Dispatch {
    fn from(queued: Queued) -> Self {
        match queued {
            Queued::Inserted | Queued::Promoted => Self::Enqueued,
            Queued::Existing => Self::AlreadyPending,
        }
    }
}

/// The log entry for builds `results` queued for `pkgbase`, and why: an
/// [`Event::BuildQueued`] once converted.
///
/// The version is named for an update only: it is what is new there, where a
/// rebuild or a retry repeats the version that was already built.
pub fn queued<'a>(
    pkgbase: &'a str,
    cause: QueueCause,
    results: &'a [PlatformUpdateResult],
) -> QueuedEntry<'a> {
    QueuedEntry {
        pkgbase,
        cause,
        results,
        retried: None,
        needed_by: None,
    }
}

/// A [`queued`] log entry, still being described.
#[must_use]
pub struct QueuedEntry<'a> {
    pkgbase: &'a str,
    cause: QueueCause,
    results: &'a [PlatformUpdateResult],
    retried: Option<aurcache_common::api::log::BuildRef>,
    needed_by: Option<&'a str>,
}

impl<'a> QueuedEntry<'a> {
    /// The builds were queued by retrying `build`.
    pub fn retrying(self, build: aurcache_common::api::log::BuildRef) -> Self {
        Self {
            retried: Some(build),
            ..self
        }
    }

    /// The builds were queued because `pkgbase` needs them.
    pub fn needed_by(self, pkgbase: &'a str) -> Self {
        Self {
            needed_by: Some(pkgbase),
            ..self
        }
    }
}

impl From<QueuedEntry<'_>> for Event {
    fn from(entry: QueuedEntry<'_>) -> Self {
        let QueuedEntry {
            pkgbase,
            cause,
            results,
            retried,
            needed_by,
        } = entry;
        Self::BuildQueued {
            pkg: pkgbase.into(),
            cause,
            builds: results
                .iter()
                .map(|result| aurcache_common::api::log::BuildRef {
                    pkgbase: pkgbase.to_string(),
                    number: result.build_number,
                })
                .collect(),
            version: (cause == QueueCause::Update)
                .then(|| results.first().map(|result| result.version.clone()))
                .flatten()
                .filter(|version| !version.is_empty()),
            retried,
            needed_by: needed_by.map(Into::into),
        }
    }
}

/// For each configured platform, check dep readiness and enqueue builds.
async fn enqueue_platform_builds(
    services: &Services,
    request: BuildRequest<'_>,
    visited: &mut HashSet<i32>,
) -> anyhow::Result<Vec<PlatformUpdateResult>> {
    let mut results = Vec::new();

    for &platform in request.pkg_model.platforms.as_slice() {
        let pending = prepare_dependencies_for_platform(
            services,
            platform,
            request.graph,
            request.trigger,
            visited,
            &request.pkg_model.name,
        )
        .await?;

        let result = match pending {
            Pending::Enqueued => {
                update_platform(
                    &services.db,
                    request.pkg_model.id,
                    platform,
                    request.version,
                    request.trigger,
                )
                .await?
            }
            Pending::WaitingForDeps | Pending::Publishing => {
                enqueue_build_if_missing(
                    &services.db,
                    request.pkg_model.id,
                    platform,
                    request.version,
                    aurcache_db::helpers::time::now_secs(),
                    pending,
                    request.trigger,
                )
                .await?
            }
        };
        results.push(PlatformUpdateResult {
            platform,
            build_id: result.build.id,
            build_number: result.build.number,
            dispatch: match (pending, result.queued) {
                (Pending::WaitingForDeps, Queued::Inserted) => Dispatch::WaitingForDeps,
                (_, queued) => queued.into(),
            },
            version: request.version.to_string(),
        });
    }

    Ok(results)
}

/// Create or reuse the pending build entry for package `pkg_id` on one platform.
///
/// If a `WAITING_FOR_DEPS` build already exists for this `(pkg, platform)`, it is promoted to
/// `ENQUEUED` rather than inserting a duplicate.  This happens when a dependency
/// finishes and the dependent was already in the pending queue waiting for it.
async fn update_platform(
    db: &DatabaseConnection,
    pkg_id: i32,
    platform: Platform,
    new_version: &str,
    trigger: BuildTrigger,
) -> anyhow::Result<EnqueueBuildResult> {
    if let Some(promoted) = promote_waiting_build(db, pkg_id, platform).await? {
        return Ok(EnqueueBuildResult {
            build: promoted,
            queued: Queued::Promoted,
        });
    }

    Ok(enqueue_build_if_missing(
        db,
        pkg_id,
        platform,
        new_version,
        aurcache_db::helpers::time::now_secs(),
        Pending::Enqueued,
        trigger,
    )
    .await?)
}

#[cfg(test)]
mod tests {
    use super::{Rebuild, package_update};
    use aurcache_activitylog::activity_utils::ActivityLog;
    use aurcache_common::build_state::BuildTrigger;
    use aurcache_db::lists::JsonList;
    use aurcache_db::testing::{build, depend, package};
    /// A repository of its own for a test that never publishes to it.
    fn test_repo() -> Arc<crate::repository::Repository> {
        Arc::new(crate::repository::Repository::new(
            tempdir().unwrap().keep(),
        ))
    }
    use crate::services::Services;
    use crate::snapshot::SnapshotStore;
    use aurcache_common::build_state::BuildState;
    use aurcache_db::prelude::{Dependencies, Packages};
    use aurcache_db::{builds, dependencies, packages};
    use aurcache_deps::AurClient;
    use git2::{Repository, Signature};
    use pacman_mirrors::platforms::Platform;
    use sea_orm::DatabaseConnection;
    use sea_orm::{
        ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
        QueryOrder, Set,
    };
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tempfile::tempdir;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, query_param},
    };

    fn rpc_deps_json(
        name: &str,
        pkgbase: &str,
        depends: &[&str],
        make_depends: &[&str],
        version: &str,
    ) -> serde_json::Value {
        json!({
            "Name": name,
            "Version": version,
            "PackageBase": pkgbase,
            "PackageBaseID": 0,
            "ID": 0,
            "NumVotes": 0,
            "Popularity": 0.0,
            "FirstSubmitted": 0,
            "LastModified": 0,
            "URLPath": null,
            "Description": null,
            "Maintainer": null,
            "URL": null,
            "OutOfDate": null,
            "Depends": depends,
            "MakeDepends": make_depends,
            "OptDepends": null,
            "CheckDepends": null,
            "Conflicts": null,
            "Provides": null,
            "Replaces": null,
            "Groups": null,
            "License": null,
            "Keywords": null,
        })
    }

    fn multiinfo_json(results: Vec<serde_json::Value>) -> serde_json::Value {
        json!({
            "type": "multiinfo",
            "resultcount": results.len(),
            "results": results,
        })
    }

    fn make_srcinfo(pkgbase: &str, version: &str, depends: &[&str]) -> String {
        let dep_lines = depends
            .iter()
            .map(|d| format!("    depends = {d}\n"))
            .collect::<String>();
        format!(
            "pkgbase = {pkgbase}\n\
             pkgver = {version}\n\
             pkgrel = 1\n\
             arch = x86_64\n\
             {dep_lines}\n\
             pkgname = {pkgbase}\n"
        )
    }

    /// Create a local bare-ish git repository at `aur_root/{pkgbase}.git`
    /// containing a PKGBUILD + .SRCINFO, standing in for the real AUR git
    /// remote (`https://aur.archlinux.org/{pkgbase}.git`) in tests. Returns
    /// the repo's filesystem path, usable directly as a git remote URL.
    fn create_aur_git_repo(
        aur_root: &Path,
        pkgbase: &str,
        version: &str,
        depends: &[&str],
    ) -> PathBuf {
        let repo_path = aur_root.join(format!("{pkgbase}.git"));

        let srcinfo = make_srcinfo(pkgbase, version, depends);
        let depends_arr = depends
            .iter()
            .map(|dep| format!("'{dep}'"))
            .collect::<Vec<_>>()
            .join(" ");
        let pkgbuild = format!(
            "pkgname={pkgbase}\npkgver={version}\npkgrel=1\narch=('x86_64')\ndepends=({depends_arr})\nsource=()\nsha256sums=()\npackage() {{\n  :\n}}\n"
        );

        crate::test_git::create_repo(
            &repo_path,
            &[("PKGBUILD", &pkgbuild), (".SRCINFO", &srcinfo)],
        );
        repo_path
    }

    /// Move the fake AUR repo at `aur_root/{pkgbase}.git` to a new version,
    /// standing in for an upstream PKGBUILD bump the store has not seen. The
    /// store cache still holds the old snapshot afterwards, which is the point.
    fn bump_aur_git_repo(aur_root: &Path, pkgbase: &str, version: &str, depends: &[&str]) {
        let repo_path = aur_root.join(format!("{pkgbase}.git"));
        let repo = Repository::open(&repo_path).unwrap();
        let depends_arr = depends
            .iter()
            .map(|dep| format!("'{dep}'"))
            .collect::<Vec<_>>()
            .join(" ");
        fs::write(
            repo_path.join("PKGBUILD"),
            format!(
                "pkgname={pkgbase}\npkgver={version}\npkgrel=1\narch=('x86_64')\ndepends=({depends_arr})\nsource=()\nsha256sums=()\npackage() {{\n  :\n}}\n"
            ),
        )
        .unwrap();
        fs::write(
            repo_path.join(".SRCINFO"),
            make_srcinfo(pkgbase, version, depends),
        )
        .unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("PKGBUILD")).unwrap();
        index.add_path(Path::new(".SRCINFO")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = Signature::now("Test", "test@example.com").unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "bump", &tree, &[&parent])
            .unwrap();
    }

    /// The services an update runs with, over `db`.
    fn services(db: &DatabaseConnection, store: SnapshotStore, client: AurClient) -> Services {
        Services {
            db: db.clone(),
            store: Arc::new(store),
            client: Arc::new(client),
            repo: test_repo(),
            activity: ActivityLog::discarding(),
        }
    }

    /// A store, and the directory its checkouts live in, which goes when this
    /// does.
    struct TestStore {
        store: SnapshotStore,
        _checkouts: tempfile::TempDir,
    }

    /// Build a `SnapshotStore` for tests: AUR sources resolve against local
    /// git repos under `aur_root` instead of the real AUR, and checkouts are
    /// kept under a fresh temp dir.
    fn test_store(aur_root: &Path) -> TestStore {
        let checkout_dir = tempdir().unwrap();
        let store = SnapshotStore::with_checkout_root_and_aur_base(
            checkout_dir.path().to_path_buf(),
            aur_root.to_string_lossy().to_string(),
        );
        TestStore {
            store,
            _checkouts: checkout_dir,
        }
    }

    fn git_pkgbuild(version: &str, depends: &[&str]) -> String {
        let depends = depends
            .iter()
            .map(|dep| format!("'{dep}'"))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "pkgname=git-parent\npkgver={version}\npkgrel=1\narch=('x86_64')\ndepends=({depends})\nsource=()\nsha256sums=()\npackage() {{\n  :\n}}\n"
        )
    }

    fn git_srcinfo(version: &str, depends: &[&str]) -> String {
        let depends = depends
            .iter()
            .map(|dep| format!("    depends = {dep}\n"))
            .collect::<String>();
        format!(
            "pkgbase = git-parent\n    pkgver = {version}\n    pkgrel = 1\n    arch = x86_64\n{depends}\npkgname = git-parent\n"
        )
    }

    fn commit_pkgbuild(repo: &Repository, message: &str, version: &str, depends: &[&str]) {
        fs::write(
            repo.workdir().unwrap().join("PKGBUILD"),
            git_pkgbuild(version, depends),
        )
        .unwrap();
        fs::write(
            repo.workdir().unwrap().join(".SRCINFO"),
            git_srcinfo(version, depends),
        )
        .unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("PKGBUILD")).unwrap();
        index.add_path(Path::new(".SRCINFO")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = Signature::now("Test", "test@example.com").unwrap();
        let parents = repo
            .head()
            .ok()
            .and_then(|head| head.target())
            .and_then(|oid| repo.find_commit(oid).ok())
            .map(|commit| vec![commit])
            .unwrap_or_default();
        let parent_refs = parents.iter().collect::<Vec<_>>();
        repo.commit(
            Some("refs/heads/main"),
            &sig,
            &sig,
            message,
            &tree,
            &parent_refs,
        )
        .unwrap();
        repo.set_head("refs/heads/main").unwrap();
        repo.checkout_head(None).unwrap();
    }

    /// A client, and the directory its official repositories are read from,
    /// which goes when this does.
    struct TestClient {
        client: AurClient,
        _repos: tempfile::TempDir,
    }

    /// A client whose official-repo cache is present and empty.
    ///
    /// Resolution asks the official repositories about every dependency, and
    /// an unreadable cache is an error rather than an empty answer -- that is
    /// what stops a mirror outage from sending `git` to the AUR. A test that
    /// wants the repositories to hold nothing therefore has to say so, by
    /// handing over a cache that is present, fresh and empty.
    async fn client_with_empty_official_repos(rpc_url: String) -> TestClient {
        let dir = tempfile::tempdir().unwrap();
        for repo in ["core", "extra", "multilib"] {
            let mut archive = Vec::new();
            {
                let encoder =
                    flate2::write::GzEncoder::new(&mut archive, flate2::Compression::default());
                let mut builder = tar::Builder::new(encoder);
                builder.finish().unwrap();
                builder.into_inner().unwrap().finish().unwrap();
            }
            std::fs::write(dir.path().join(format!("{repo}.db.tar.gz")), &archive).unwrap();
        }
        let client = AurClient::with_urls_and_paths(
            rpc_url,
            // Never read: nothing in the cache is stale, so no download is
            // attempted and no mirror is needed.
            dir.path().join("no-mirrorlist"),
            dir.path().to_path_buf(),
        );
        // Present and empty: "the official repositories hold nothing", as
        // opposed to "they could not be read", which resolution refuses to
        // answer.
        client.official.refresh().await.unwrap();
        TestClient {
            client,
            _repos: dir,
        }
    }

    #[tokio::test]
    async fn package_update_queues_dependency_builds_before_parent_when_constraints_tighten() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "parent", "2.0.0", &["child>=2.0"]);
        create_aur_git_repo(aur_root.path(), "child", "2.0.0", &[]);

        Mock::given(method("GET"))
            .and(path("/rpc/v5/info"))
            .and(query_param("arg[]", "child"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                    "child",
                    "child",
                    &[],
                    &[],
                    "2.0.0",
                )])),
            )
            .mount(&server)
            .await;

        let parent = package("parent").insert(&db).await;
        let child = package("child").dependency_only().insert(&db).await;
        depend(&db, &parent, &child, ">=1.0").await;
        build(&child).insert(&db).await;

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        let results = package_update(
            &services(&db, store, client),
            parent.clone(),
            Rebuild::Never,
            BuildTrigger::User,
        )
        .await
        .unwrap()
        .builds();

        assert!(
            results
                .iter()
                .all(|r| r.dispatch != super::Dispatch::Enqueued),
            "parent should wait for dependency rebuild"
        );

        let updated_dep = Dependencies::find()
            .filter(dependencies::Column::DependentId.eq(parent.id))
            .filter(dependencies::Column::DependeeId.eq(child.id))
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated_dep.version_constraint, ">=2.0");

        let parent_builds = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(parent.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(
            parent_builds.len(),
            1,
            "parent should have a WAITING_FOR_DEPS build while dependency rebuilds"
        );
        assert_eq!(
            parent_builds[0].status,
            BuildState::WaitingForDeps,
            "parent build should be WAITING_FOR_DEPS"
        );
        // The request's own trigger, on the build left waiting as much as on
        // one queued outright: `AutoUpdate` for everything would make an
        // operator's rebuild indistinguishable from the scheduler.
        assert_eq!(parent_builds[0].trigger, BuildTrigger::User);

        let child_builds = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(child.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(
            child_builds.len(),
            2,
            "dependency should get a new rebuild queued"
        );
        let rebuild = child_builds
            .iter()
            .find(|b| b.status != BuildState::Successful)
            .expect("the dependency's new build");
        assert_eq!(
            rebuild.trigger,
            BuildTrigger::User,
            "a dependency rebuilt for the request is part of the request"
        );

        let parent_after = Packages::find_by_id(parent.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parent_after.status, BuildState::WaitingForDeps);
        assert_eq!(parent_after.upstream_version.as_deref(), Some("2.0.0-1"));
    }

    /// A package built at 1.0, depended on by whatever the test links to it.
    async fn built_package(
        db: &DatabaseConnection,
        name: &str,
        requested: bool,
    ) -> packages::Model {
        let pkg = package(name);
        let pkg = if requested {
            pkg
        } else {
            pkg.dependency_only()
        };
        let pkg = pkg.insert(db).await;
        build(&pkg).insert(db).await;
        pkg
    }

    /// Every dependency the update leaves unsatisfied gets a build, not only
    /// the first one found: the parent is promoted once all of them are
    /// satisfied, so a second one left unbuilt would hold it back for ever.
    #[tokio::test]
    async fn package_update_queues_every_unsatisfied_dependency() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let aur_root = tempdir().unwrap();
        create_aur_git_repo(
            aur_root.path(),
            "parent",
            "2.0.0",
            &["one>=2.0", "two>=2.0"],
        );
        create_aur_git_repo(aur_root.path(), "one", "2.0.0", &[]);
        create_aur_git_repo(aur_root.path(), "two", "2.0.0", &[]);
        for name in ["one", "two"] {
            Mock::given(method("GET"))
                .and(path("/rpc/v5/info"))
                .and(query_param("arg[]", name))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                        name,
                        name,
                        &[],
                        &[],
                        "2.0.0",
                    )])),
                )
                .mount(&server)
                .await;
        }

        let parent = built_package(&db, "parent", true).await;
        let mut dependees = vec![];
        for name in ["one", "two"] {
            let dependee = built_package(&db, name, false).await;
            depend(&db, &parent, &dependee, ">=1.0").await;
            dependees.push(dependee);
        }

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        package_update(
            &services(&db, store, client),
            parent,
            Rebuild::Never,
            BuildTrigger::User,
        )
        .await
        .unwrap();

        for dependee in dependees {
            let pending = builds::Entity::find()
                .filter(builds::Column::PkgId.eq(dependee.id))
                .filter(builds::Column::Status.ne(BuildState::Successful))
                .count(&db)
                .await
                .unwrap();
            assert_eq!(pending, 1, "{} must get a build of its own", dependee.name);
        }
    }

    #[tokio::test]
    async fn package_update_does_not_queue_non_leaf_dependency_builds() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "parent", "2.0.0", &["child>=2.0"]);
        create_aur_git_repo(aur_root.path(), "child", "2.0.0", &["grandchild>=2.0"]);
        create_aur_git_repo(aur_root.path(), "grandchild", "2.0.0", &[]);

        Mock::given(method("GET"))
            .and(path("/rpc/v5/info"))
            .and(query_param("arg[]", "child"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                    "child",
                    "child",
                    &["grandchild>=2.0"],
                    &[],
                    "2.0.0",
                )])),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rpc/v5/info"))
            .and(query_param("arg[]", "grandchild"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                    "grandchild",
                    "grandchild",
                    &[],
                    &[],
                    "2.0.0",
                )])),
            )
            .mount(&server)
            .await;

        let parent = package("parent").insert(&db).await;
        let child = package("child").dependency_only().insert(&db).await;
        let grandchild = package("grandchild").dependency_only().insert(&db).await;
        depend(&db, &parent, &child, ">=1.0").await;
        depend(&db, &child, &grandchild, ">=1.0").await;
        build(&child).insert(&db).await;
        build(&grandchild).insert(&db).await;

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        let results = package_update(
            &services(&db, store, client),
            parent.clone(),
            Rebuild::Never,
            BuildTrigger::User,
        )
        .await
        .unwrap()
        .builds();

        assert!(
            results
                .iter()
                .all(|r| r.dispatch != super::Dispatch::Enqueued),
            "parent should wait for transitive dependency rebuilds"
        );

        let parent_builds = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(parent.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(
            parent_builds.len(),
            1,
            "parent should have a WAITING_FOR_DEPS build while transitive dependency rebuilds"
        );
        assert_eq!(
            parent_builds[0].status,
            BuildState::WaitingForDeps,
            "parent build should be WAITING_FOR_DEPS"
        );

        let child_builds = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(child.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(
            child_builds.len(),
            2,
            "non-leaf dependency should get a WAITING_FOR_DEPS build while grandchild rebuilds"
        );
        let child_pending = child_builds
            .iter()
            .find(|b| b.status == BuildState::WaitingForDeps);
        assert!(
            child_pending.is_some(),
            "child should have a WAITING_FOR_DEPS build"
        );

        let grandchild_build_count = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(grandchild.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(
            grandchild_build_count, 2,
            "leaf transitive dependency should be queued first"
        );

        let child_after = Packages::find_by_id(child.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child_after.status, BuildState::WaitingForDeps);
        assert_eq!(child_after.upstream_version.as_deref(), Some("2.0.0-1"));
    }

    #[tokio::test]
    async fn force_rebuild_does_not_queue_non_leaf_dependency_builds() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "parent", "2.0.0", &["child>=2.0"]);
        create_aur_git_repo(aur_root.path(), "child", "2.0.0", &["grandchild>=2.0"]);
        create_aur_git_repo(aur_root.path(), "grandchild", "2.0.0", &[]);

        Mock::given(method("GET"))
            .and(path("/rpc/v5/info"))
            .and(query_param("arg[]", "child"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                    "child",
                    "child",
                    &["grandchild>=2.0"],
                    &[],
                    "2.0.0",
                )])),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/rpc/v5/info"))
            .and(query_param("arg[]", "grandchild"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                    "grandchild",
                    "grandchild",
                    &[],
                    &[],
                    "2.0.0",
                )])),
            )
            .mount(&server)
            .await;

        let parent = package("parent").insert(&db).await;
        let child = package("child").dependency_only().insert(&db).await;
        let grandchild = package("grandchild").dependency_only().insert(&db).await;
        depend(&db, &parent, &child, ">=1.0").await;
        depend(&db, &child, &grandchild, ">=1.0").await;
        build(&child).insert(&db).await;
        build(&grandchild).insert(&db).await;

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        let results = package_update(
            &services(&db, store, client),
            parent.clone(),
            Rebuild::Always,
            BuildTrigger::User,
        )
        .await
        .unwrap()
        .builds();

        assert!(
            results
                .iter()
                .all(|r| r.dispatch != super::Dispatch::Enqueued),
            "forced rebuild should still wait for transitive dependency rebuilds"
        );

        let parent_builds = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(parent.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(
            parent_builds.len(),
            1,
            "forced rebuild should insert a WAITING_FOR_DEPS build while transitive deps rebuild"
        );
        assert_eq!(
            parent_builds[0].status,
            BuildState::WaitingForDeps,
            "parent build should be WAITING_FOR_DEPS"
        );

        let child_builds = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(child.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(
            child_builds.len(),
            2,
            "forced rebuild should give non-leaf dependency a WAITING_FOR_DEPS build"
        );
        let child_pending = child_builds
            .iter()
            .find(|b| b.status == BuildState::WaitingForDeps);
        assert!(
            child_pending.is_some(),
            "child should have a WAITING_FOR_DEPS build during forced rebuild"
        );

        let grandchild_build_count = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(grandchild.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(
            grandchild_build_count, 2,
            "forced rebuild should enqueue only the leaf transitive dependency first"
        );
    }

    #[tokio::test]
    async fn git_update_refreshes_dependency_rows() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        Mock::given(method("GET"))
            .and(path("/rpc/v5/info"))
            .and(query_param("arg[]", "new-dep"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                    "new-dep",
                    "new-dep",
                    &[],
                    &[],
                    "2.0.0",
                )])),
            )
            .mount(&server)
            .await;

        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        commit_pkgbuild(&repo, "initial", "1.0.0", &["old-dep>=1.0"]);

        let parent = package("git-parent")
            .source(packages::SourceData::Git {
                spec: packages::GitSourceSpec {
                    url: dir.path().to_string_lossy().to_string(),
                    r#ref: "main".to_string(),
                    subfolder: ".".to_string(),
                },
            })
            .insert(&db)
            .await;

        let old_dep = package("old-dep").dependency_only().insert(&db).await;

        let new_dep = package("new-dep")
            .version("2.0.0")
            .dependency_only()
            .insert(&db)
            .await;

        depend(&db, &parent, &old_dep, ">=1.0").await;
        build(&parent).insert(&db).await;
        build(&new_dep).version("2.0.0").insert(&db).await;

        commit_pkgbuild(&repo, "updated", "2.0.0", &["new-dep>=2.0"]);

        let checkout_dir = tempdir().unwrap();
        let store = SnapshotStore::with_checkout_root(checkout_dir.path().to_path_buf());
        let build_ids = package_update(
            &services(&db, store, client),
            parent.clone(),
            Rebuild::Never,
            BuildTrigger::User,
        )
        .await
        .unwrap()
        .builds();

        assert_eq!(
            build_ids.len(),
            1,
            "parent should enqueue once deps are refreshed"
        );

        let deps = Dependencies::find()
            .filter(dependencies::Column::DependentId.eq(parent.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(deps.len(), 1, "stale git dependency rows should be removed");
        assert_eq!(deps[0].dependee_id, new_dep.id);
        assert_eq!(deps[0].version_constraint, ">=2.0");

        let parent_after = Packages::find_by_id(parent.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parent_after.upstream_version.as_deref(), Some("2.0.0-1"));
    }

    /// A name that moves from a package's own split packages to a new AUR
    /// dependency: the package's names are recorded first, so the dependency
    /// is free to take it.
    #[tokio::test]
    async fn a_split_name_can_move_to_a_new_dependency() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        Mock::given(method("GET"))
            .and(path("/rpc/v5/info"))
            .and(query_param("arg[]", "new-dep"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                    "new-dep",
                    "new-dep",
                    &[],
                    &[],
                    "2.0.0",
                )])),
            )
            .mount(&server)
            .await;
        let aur_root = tempdir().unwrap();
        crate::test_git::create_repo(
            &aur_root.path().join("new-dep.git"),
            &[
                ("PKGBUILD", "pkgname=new-dep\npkgver=2.0.0\npkgrel=1\n"),
                (".SRCINFO", &make_srcinfo("new-dep", "2.0.0", &[])),
            ],
        );
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        commit_pkgbuild(&repo, "split off new-dep", "2.0.0", &["new-dep"]);
        let parent = package("git-parent")
            .source(packages::SourceData::Git {
                spec: packages::GitSourceSpec {
                    url: dir.path().to_string_lossy().to_string(),
                    r#ref: "main".to_string(),
                    subfolder: ".".to_string(),
                },
            })
            .with(|row| {
                row.split_packages = Set(Some(JsonList::new(["git-parent", "new-dep"])));
            })
            .insert(&db)
            .await;
        let TestStore { store, _checkouts } = test_store(aur_root.path());

        package_update(
            &services(&db, store, client),
            parent,
            Rebuild::Never,
            BuildTrigger::User,
        )
        .await
        .unwrap();

        let names: Vec<String> = Packages::find()
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["git-parent", "new-dep"]);
    }

    /// What [`two_providers_of_one_name`] sets up.
    struct TwoProviders {
        parent: packages::Model,
        /// `mydep`, which carries the name.
        by_name: packages::Model,
        /// `mydep-git`, which only provides it.
        by_provides: packages::Model,
    }

    /// Set up a git package declaring `mydep`, with two tracked packages able
    /// to satisfy it: `mydep`, which carries the name, and `mydep-git`, which
    /// only provides it. Ranking prefers the first.
    async fn two_providers_of_one_name(db: &DatabaseConnection, repo_path: &Path) -> TwoProviders {
        let parent = package("git-parent")
            .with(|p| p.build_flags = Set(Default::default()))
            .source(packages::SourceData::Git {
                spec: packages::GitSourceSpec {
                    url: repo_path.to_string_lossy().to_string(),
                    r#ref: "main".to_string(),
                    subfolder: String::new(),
                },
            })
            .insert(db)
            .await;

        // Requested, as package() makes them, so the loser is not swept as an
        // orphan and the assertion is about the edge and nothing else.
        let provider = async |name: &str, provides: Option<serde_json::Value>| {
            package(name)
                .with(|p| p.build_flags = Set(Default::default()))
                .with(|p| {
                    p.provides = Set(provides.map(|value| value.to_string().parse().unwrap()));
                })
                .insert(db)
                .await
        };

        let by_name = provider("mydep", None).await;
        let by_provides = provider("mydep-git", Some(json!(["mydep"]))).await;
        TwoProviders {
            parent,
            by_name,
            by_provides,
        }
    }

    /// A dependency someone repointed by hand survives re-resolution.
    ///
    /// Every edge is recomputed from the declared names, so the existing edge
    /// has to be an input to that or the ranking takes the choice straight
    /// back: `mydep` carries the name and `mydep-git` only provides it.
    #[tokio::test]
    async fn a_repointed_dependency_survives_a_resync() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        commit_pkgbuild(&repo, "initial", "1.0.0", &["mydep"]);

        let TwoProviders {
            parent,
            by_provides,
            ..
        } = two_providers_of_one_name(&db, dir.path()).await;

        // The hand-picked edge, as an "update this link" action would leave it.
        depend(&db, &parent, &by_provides, "").await;

        let checkout_dir = tempdir().unwrap();
        let store = SnapshotStore::with_checkout_root(checkout_dir.path().to_path_buf());
        super::package_resync_dependencies(&services(&db, store, client), &parent)
            .await
            .unwrap();

        let deps = Dependencies::find()
            .filter(dependencies::Column::DependentId.eq(parent.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(
            deps[0].dependee_id, by_provides.id,
            "the existing edge should outrank the better-ranked candidate"
        );
    }

    /// The control: with no edge to prefer, the same two candidates resolve
    /// the other way round. Without this the test above would pass on a
    /// resolver that simply never changed its mind.
    #[tokio::test]
    async fn ranking_picks_the_provider_when_there_is_no_edge_yet() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        commit_pkgbuild(&repo, "initial", "1.0.0", &["mydep"]);

        let TwoProviders {
            parent, by_name, ..
        } = two_providers_of_one_name(&db, dir.path()).await;

        let checkout_dir = tempdir().unwrap();
        let store = SnapshotStore::with_checkout_root(checkout_dir.path().to_path_buf());
        super::package_resync_dependencies(&services(&db, store, client), &parent)
            .await
            .unwrap();

        let deps = Dependencies::find()
            .filter(dependencies::Column::DependentId.eq(parent.id))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].dependee_id, by_name.id);
    }

    #[tokio::test]
    async fn force_rebuild_after_failure_queues_new_build() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "mypkg", "1.0.0", &[]);

        // Simulate package that previously failed its first build.
        let pkg = package("mypkg")
            .status(BuildState::Failed)
            .insert(&db)
            .await;

        // The first (failed) build record.
        build(&pkg).status(BuildState::Failed).insert(&db).await;

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        let build_ids = package_update(
            &services(&db, store, client),
            pkg.clone(),
            Rebuild::Always,
            BuildTrigger::User,
        )
        .await
        .unwrap()
        .builds();

        assert_eq!(
            build_ids.len(),
            1,
            "force rebuild should queue exactly one build"
        );

        // Verify the new build row exists with ENQUEUED status.
        let enqueued_build = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(pkg.id))
            .filter(builds::Column::Status.eq(BuildState::Enqueued))
            .one(&db)
            .await
            .unwrap();
        assert!(
            enqueued_build.is_some(),
            "a new ENQUEUED build row should exist after force rebuild"
        );

        // The total build count should be 2 (the original failed + new enqueued).
        let total_builds = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(pkg.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(total_builds, 2, "there should be 2 build records total");
    }

    /// A forced rebuild resolves what upstream has *now*, not what the last
    /// version check cached: the update refreshes the source snapshot first,
    /// so a PKGBUILD bumped after the last check (a pkgrel-only fix, say)
    /// builds at the new version instead of silently rebuilding the old one.
    #[tokio::test]
    async fn forced_rebuild_refreshes_the_snapshot_before_building() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "mypkg", "1.0.0", &[]);

        let pkg = package("mypkg")
            .status(BuildState::Failed)
            .insert(&db)
            .await;

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        let services = services(&db, store, client);

        // Prime the cache: the first rebuild resolves and remembers 1.0.0.
        package_update(&services, pkg.clone(), Rebuild::Always, BuildTrigger::User)
            .await
            .unwrap();

        // Upstream moves, with no version check in between to notice.
        // That build fails, as the reported scenario's first attempt did: a
        // still-pending build would be reused as-is instead of re-resolved.
        for build in builds::Entity::find()
            .filter(builds::Column::PkgId.eq(pkg.id))
            .all(&db)
            .await
            .unwrap()
        {
            let mut active = build.into_active_model();
            active.status = Set(BuildState::Failed);
            active.update(&db).await.unwrap();
        }

        // Upstream moves, with no version check in between to notice.
        bump_aur_git_repo(aur_root.path(), "mypkg", "1.0.1", &[]);

        // The rebuild must pick up 1.0.1, not requeue the cached 1.0.0.
        package_update(&services, pkg.clone(), Rebuild::Always, BuildTrigger::User)
            .await
            .unwrap();

        let versions: Vec<String> = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(pkg.id))
            .filter(builds::Column::Status.eq(BuildState::Enqueued))
            .all(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.version)
            .collect();
        assert!(
            versions.iter().any(|v| v == "1.0.1-1"),
            "a rebuild after an upstream bump should enqueue the new version, got: {versions:?}"
        );
    }

    /// Auto-update rebuilds an unchanged version only for a package that tracks
    /// VCS sources. For anything else the flag with no newer source is a
    /// snapshot that has not caught up, and forcing it would rebuild the same
    /// version on every pass.
    #[tokio::test]
    async fn auto_update_forces_only_packages_with_vcs_sources() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let aur_root = tempdir().unwrap();
        let mut ids = std::collections::HashMap::new();
        for name in ["plain", "tracks-git"] {
            create_aur_git_repo(aur_root.path(), name, "1.0.0", &[]);
            // Built at the version its source still reports, and flagged anyway.
            let pkg = package(name)
                .out_of_date()
                .version("1.0.0-1")
                .with(|p| p.build_flags = Set(Default::default()))
                .insert(&db)
                .await;
            build(&pkg).version("1.0.0-1").insert(&db).await;
            ids.insert(name, pkg.id);
        }
        aurcache_db::package_vcs_sources::ActiveModel {
            package_id: Set(ids["tracks-git"]),
            source_url: Set("git+https://example.com/repo.git".to_string()),
            last_commit: Set("abc".to_string()),
            updated_at: Set(1),
            ..Default::default()
        }
        .save(&db)
        .await
        .unwrap();

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        let services = services(&db, store, client);
        super::package_update_all_outdated(&services).await.unwrap();

        let queued_for = |name: &'static str| {
            let db = db.clone();
            let id = ids[name];
            async move {
                builds::Entity::find()
                    .filter(builds::Column::PkgId.eq(id))
                    .count(&db)
                    .await
                    .unwrap()
                    - 1
            }
        };
        assert_eq!(
            queued_for("tracks-git").await,
            1,
            "the VCS package rebuilds"
        );
        assert_eq!(
            queued_for("plain").await,
            0,
            "an unchanged version with no VCS source is not rebuilt"
        );
        let scheduled = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(ids["tracks-git"]))
            .filter(builds::Column::Status.eq(BuildState::Enqueued))
            .one(&db)
            .await
            .unwrap()
            .expect("the queued rebuild");
        assert_eq!(
            scheduled.trigger,
            BuildTrigger::AutoUpdate,
            "the scheduler's builds say they are the scheduler's"
        );
    }

    /// A dependency an update drops is marked orphaned rather than deleted:
    /// its row and its builds stay, for the sweep to delete once the grace is
    /// over, so undoing the change finds it still built.
    #[tokio::test]
    async fn update_marks_orphaned_dependency_package() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        // A v2.0.0 no longer depends on B
        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "parent", "2.0.0", &[]);

        let parent = package("parent").insert(&db).await;
        let child = package("child").dependency_only().insert(&db).await;
        depend(&db, &parent, &child, ">=1.0").await;
        build(&child).insert(&db).await;

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        package_update(
            &services(&db, store, client),
            parent.clone(),
            Rebuild::Never,
            BuildTrigger::User,
        )
        .await
        .unwrap();

        let dep_count = dependencies::Entity::find()
            .filter(dependencies::Column::DependentId.eq(parent.id))
            .filter(dependencies::Column::DependeeId.eq(child.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(
            dep_count, 0,
            "dependency link from parent to child should be removed"
        );

        let child_in_db = packages::Entity::find_by_id(child.id)
            .one(&db)
            .await
            .unwrap()
            .expect("an orphan is kept for the grace period");
        assert!(
            child_in_db.orphaned_at.is_some(),
            "nothing needs the child any more"
        );
        let build_count = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(child.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(build_count, 1, "the orphan keeps its builds");
    }

    /// An upstream update that needs an orphan again links the same row and
    /// clears its mark: undoing the drop costs no rebuild.
    #[tokio::test]
    async fn an_update_takes_back_the_orphan_it_needs() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        // Parent 2.0.0 depends on the child again.
        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "parent", "2.0.0", &["child"]);

        let parent = package("parent").insert(&db).await;
        let child = package("child")
            .dependency_only()
            .with(|row| row.orphaned_at = Set(Some(1)))
            .insert(&db)
            .await;
        build(&child).insert(&db).await;

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        package_update(
            &services(&db, store, client),
            parent.clone(),
            Rebuild::Never,
            BuildTrigger::User,
        )
        .await
        .unwrap();

        let linked = Dependencies::find()
            .filter(dependencies::Column::DependentId.eq(parent.id))
            .filter(dependencies::Column::DependeeId.eq(child.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(linked, 1, "the update links the orphan's row");
        let child_in_db = packages::Entity::find_by_id(child.id)
            .one(&db)
            .await
            .unwrap()
            .expect("the orphan's row");
        assert_eq!(child_in_db.orphaned_at, None, "it is needed again");
        let build_count = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(child.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(build_count, 1, "no rebuild for the orphan");
    }

    /// Auto-update leaves an orphan out of date while it waits to be
    /// deleted.
    #[tokio::test]
    async fn auto_update_skips_orphans() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        let aur_root = tempdir().unwrap();
        let mut ids = std::collections::HashMap::new();
        for (name, orphaned_at) in [("needed", None), ("orphan", Some(1))] {
            create_aur_git_repo(aur_root.path(), name, "2.0.0", &[]);
            let pkg = package(name)
                .dependency_only()
                .out_of_date()
                .version("2.0.0-1")
                .with(|p| p.orphaned_at = Set(orphaned_at))
                .insert(&db)
                .await;
            build(&pkg).version("1.0.0-1").insert(&db).await;
            ids.insert(name, pkg.id);
        }

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        super::package_update_all_outdated(&services(&db, store, client))
            .await
            .unwrap();

        let builds_of = |name: &'static str| {
            let db = db.clone();
            let id = ids[name];
            async move {
                builds::Entity::find()
                    .filter(builds::Column::PkgId.eq(id))
                    .count(&db)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(builds_of("needed").await, 2, "an update is queued");
        assert_eq!(builds_of("orphan").await, 1, "the orphan is left alone");
    }

    /// An update earlier in the pass that orphans an outdated dependency
    /// takes it out of the pass: it is not updated while it waits.
    #[tokio::test]
    async fn auto_update_skips_what_the_pass_orphaned() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;

        // `app` 2.0.0 no longer depends on `zlib`, which the pass reaches later.
        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "app", "2.0.0", &[]);
        create_aur_git_repo(aur_root.path(), "zlib", "2.0.0", &[]);
        let app = package("app")
            .out_of_date()
            .version("2.0.0-1")
            .insert(&db)
            .await;
        build(&app).version("1.0.0-1").insert(&db).await;
        let zlib = package("zlib")
            .dependency_only()
            .out_of_date()
            .version("2.0.0-1")
            .insert(&db)
            .await;
        build(&zlib).version("1.0.0-1").insert(&db).await;
        depend(&db, &app, &zlib, "").await;

        let TestStore { store, _checkouts } = test_store(aur_root.path());
        super::package_update_all_outdated(&services(&db, store, client))
            .await
            .unwrap();

        let zlib_builds = builds::Entity::find()
            .filter(builds::Column::PkgId.eq(zlib.id))
            .count(&db)
            .await
            .unwrap();
        assert_eq!(zlib_builds, 1, "the orphan is left alone");
        let zlib = packages::Entity::find_by_id(zlib.id)
            .one(&db)
            .await
            .unwrap()
            .expect("the orphan is kept");
        assert!(zlib.orphaned_at.is_some());
    }

    /// A refresh whose source now builds a name that another package builds
    /// is refused: the package keeps its names, and nothing is queued.
    #[tokio::test]
    async fn a_refresh_taking_another_packages_name_is_refused() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        let aur_root = tempdir().unwrap();
        crate::test_git::create_repo(
            &aur_root.path().join("mypkg.git"),
            &[
                ("PKGBUILD", "pkgbase=mypkg\npkgname=(mypkg taken)\n"),
                (
                    ".SRCINFO",
                    &format!("{}pkgname = taken\n", make_srcinfo("mypkg", "1.0.0", &[])),
                ),
            ],
        );
        let pkg = package("mypkg").insert(&db).await;
        package("other")
            .with(|row| {
                row.split_packages = Set(Some(JsonList::new(["other", "taken"])));
            })
            .insert(&db)
            .await;
        let TestStore { store, _checkouts } = test_store(aur_root.path());

        let err = package_update(
            &services(&db, store, client),
            pkg.clone(),
            Rebuild::Always,
            BuildTrigger::User,
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("'taken' is already built by package 'other'"),
            "{err}"
        );
        let after = Packages::find_by_id(pkg.id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.split_packages, None);
        assert_eq!(builds::Entity::find().count(&db).await.unwrap(), 0);
    }

    /// A version every platform has built is an outcome, not a failure: the
    /// API answers it differently from a broken source.
    #[tokio::test]
    async fn an_unchanged_version_is_up_to_date() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "uptodate", "1.0.0", &[]);
        let pkg = built_package(&db, "uptodate", true).await;
        builds::Entity::update_many()
            .col_expr(
                builds::Column::Version,
                sea_orm::sea_query::Expr::value("1.0.0-1"),
            )
            .exec(&db)
            .await
            .unwrap();
        let TestStore { store, _checkouts } = test_store(aur_root.path());
        let services = services(&db, store, client);
        let update = package_update(&services, pkg, Rebuild::Never, BuildTrigger::User)
            .await
            .unwrap();
        assert!(
            matches!(&update, super::Update::UpToDate(up) if up.version == "1.0.0-1"),
            "{update:?}"
        );
    }

    #[tokio::test]
    async fn unchanged_version_queues_only_platforms_without_a_success() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "multiarch", "1.0.0", &[]);
        let pkg = built_package(&db, "multiarch", true).await;
        builds::Entity::update_many()
            .col_expr(
                builds::Column::Version,
                sea_orm::sea_query::Expr::value("1.0.0-1"),
            )
            .exec(&db)
            .await
            .unwrap();
        let mut model = pkg.into_active_model();
        model.platforms = Set("x86_64;aarch64".parse().unwrap());
        let pkg = model.update(&db).await.unwrap();
        let TestStore { store, _checkouts } = test_store(aur_root.path());
        let services = services(&db, store, client);
        let results = package_update(&services, pkg, Rebuild::Never, BuildTrigger::User)
            .await
            .unwrap()
            .builds();
        assert_eq!(results.len(), 1);
        let queued = builds::Entity::find_by_id(results[0].build_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.platform, Platform::Aarch64);
        assert_eq!(queued.status, BuildState::Enqueued);
    }

    #[tokio::test]
    async fn resync_reconciles_existing_builds_in_both_directions() {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        commit_pkgbuild(&repo, "initial", "1.0.0", &["mydep"]);
        let TwoProviders { parent, .. } = two_providers_of_one_name(&db, dir.path()).await;
        let pending = build(&parent)
            .status(BuildState::Enqueued)
            .version("1.0.0-1")
            .with(|b| b.start_time = Set(None))
            .with(|b| b.end_time = Set(None))
            .insert(&db)
            .await;
        let checkout = tempdir().unwrap();
        let services = services(
            &db,
            SnapshotStore::with_checkout_root(checkout.path().to_path_buf()),
            client,
        );
        super::package_resync_dependencies(&services, &parent)
            .await
            .unwrap();
        assert_eq!(
            builds::Entity::find_by_id(pending.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .status,
            BuildState::WaitingForDeps
        );
        commit_pkgbuild(&repo, "remove dependency", "1.0.0", &[]);
        services.store.refresh(&parent.source_data).await.unwrap();
        super::package_resync_dependencies(&services, &parent)
            .await
            .unwrap();
        assert_eq!(
            builds::Entity::find_by_id(pending.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .status,
            BuildState::Enqueued
        );
        assert_eq!(
            Packages::find_by_id(parent.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .status,
            BuildState::Enqueued
        );
    }

    #[tokio::test]
    async fn failed_edit_keeps_configuration_and_dependency_edges() {
        use sea_orm::ConnectionTrait;
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        commit_pkgbuild(&repo, "initial", "1.0.0", &["mydep"]);
        let TwoProviders {
            parent, by_name, ..
        } = two_providers_of_one_name(&db, dir.path()).await;
        depend(&db, &parent, &by_name, "").await;
        let checkout = tempdir().unwrap();
        let services = services(
            &db,
            SnapshotStore::with_checkout_root(checkout.path().to_path_buf()),
            client,
        );
        let mut proposed = parent.clone();
        proposed.platforms = "x86_64;aarch64".parse().unwrap();
        proposed.patch = Some("invalid patch".into());
        assert!(
            super::edit_package(&services, &parent, &proposed)
                .await
                .is_err()
        );
        assert_eq!(
            Packages::find_by_id(parent.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            parent
        );

        // Fail after the configuration write, while removing the old edges.
        proposed.patch = None;
        commit_pkgbuild(&repo, "remove dependency", "1.0.0", &[]);
        services.store.refresh(&parent.source_data).await.unwrap();
        db.execute_unprepared("CREATE TRIGGER fail_edge_delete BEFORE DELETE ON dependencies BEGIN SELECT RAISE(ABORT, 'injected edge failure'); END").await.unwrap();
        assert!(
            super::edit_package(&services, &parent, &proposed)
                .await
                .is_err()
        );
        assert_eq!(
            Packages::find_by_id(parent.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap(),
            parent
        );
        assert_eq!(Dependencies::find().count(&db).await.unwrap(), 1);
        db.execute_unprepared("DROP TRIGGER fail_edge_delete")
            .await
            .unwrap();
        super::edit_package(&services, &parent, &proposed)
            .await
            .unwrap();
        assert_eq!(
            Packages::find_by_id(parent.id)
                .one(&db)
                .await
                .unwrap()
                .unwrap()
                .platforms,
            proposed.platforms
        );
        assert_eq!(Dependencies::find().count(&db).await.unwrap(), 0);
    }

    /// A package, `parent`, whose source declares `newdep` and whose rows do
    /// not yet. `newdep` needs `lib>=2.0`; `lib` is at 2.0.0 in the AUR, and
    /// tracked and built at 1.0.0.
    struct NewDep {
        db: DatabaseConnection,
        services: Services,
        parent: packages::Model,
        _server: MockServer,
        _repos: tempfile::TempDir,
        _aur_root: tempfile::TempDir,
        _checkouts: tempfile::TempDir,
    }

    async fn new_dep() -> NewDep {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        let aur_root = tempdir().unwrap();
        create_aur_git_repo(aur_root.path(), "parent", "1.0.0", &["newdep"]);
        create_aur_git_repo(aur_root.path(), "newdep", "1.0.0", &["lib>=2.0"]);
        create_aur_git_repo(aur_root.path(), "lib", "2.0.0", &[]);
        Mock::given(method("GET"))
            .and(path("/rpc/v5/info"))
            .and(query_param("arg[]", "newdep"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(multiinfo_json(vec![rpc_deps_json(
                    "newdep",
                    "newdep",
                    &["lib>=2.0"],
                    &[],
                    "1.0.0",
                )])),
            )
            .mount(&server)
            .await;
        built_package(&db, "lib", false).await;
        let TestStore { store, _checkouts } = test_store(aur_root.path());
        NewDep {
            services: services(&db, store, client),
            parent: package("parent").insert(&db).await,
            db,
            _server: server,
            _repos,
            _aur_root: aur_root,
            _checkouts,
        }
    }

    /// The statuses of `pkgbase`'s builds on `platform`, oldest first.
    async fn build_states(
        db: &DatabaseConnection,
        pkgbase: &str,
        platform: Platform,
    ) -> Vec<BuildState> {
        let pkg = Packages::find()
            .filter(packages::Column::Name.eq(pkgbase))
            .one(db)
            .await
            .unwrap()
            .unwrap();
        builds::Entity::find()
            .filter(builds::Column::PkgId.eq(pkg.id))
            .filter(builds::Column::Platform.eq(platform))
            .order_by_asc(builds::Column::Id)
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.status)
            .collect()
    }

    /// A dependency that an up-to-date update inserts is updated as one that
    /// the parent waits on would be: built, after a rebuild of what it needs.
    #[tokio::test]
    async fn an_up_to_date_update_updates_the_dependency_it_inserts() {
        let NewDep {
            db,
            services,
            parent,
            ..
        } = &new_dep().await;
        build(parent).version("1.0.0-1").insert(db).await;

        let update = package_update(services, parent.clone(), Rebuild::Never, BuildTrigger::User)
            .await
            .unwrap();

        assert!(matches!(update, super::Update::UpToDate(_)), "{update:?}");
        assert_eq!(
            build_states(db, "newdep", Platform::X86_64).await,
            [BuildState::WaitingForDeps]
        );
        assert_eq!(
            build_states(db, "lib", Platform::X86_64).await,
            [BuildState::Successful, BuildState::Enqueued]
        );
    }

    /// The same for a dependency that an edit inserts: built on both platforms
    /// that the edit gives the package, and `lib`, which is tracked for x86_64
    /// only, rebuilt there.
    #[tokio::test]
    async fn an_edit_updates_the_dependency_it_inserts() {
        let NewDep {
            db,
            services,
            parent,
            ..
        } = &new_dep().await;
        // Any edit that changes the graph's inputs resolves it again.
        let mut proposed = parent.clone();
        proposed.platforms = "x86_64;aarch64".parse().unwrap();
        super::edit_package(services, parent, &proposed)
            .await
            .unwrap();

        for platform in [Platform::X86_64, Platform::Aarch64] {
            assert_eq!(
                build_states(db, "newdep", platform).await,
                [BuildState::WaitingForDeps],
                "{platform}"
            );
        }
        assert_eq!(
            build_states(db, "lib", Platform::X86_64).await,
            [BuildState::Successful, BuildState::Enqueued]
        );
    }

    /// A dependency row that has no build, whatever left it so, is built by
    /// the parent's next update, even one that finds the parent current.
    #[tokio::test]
    async fn an_up_to_date_update_builds_a_dependency_left_unbuilt() {
        let NewDep {
            db,
            services,
            parent,
            ..
        } = &new_dep().await;
        crate::package::add::insert_dependency(services, parent, "newdep")
            .await
            .unwrap();
        build(parent).version("1.0.0-1").insert(db).await;

        let update = package_update(services, parent.clone(), Rebuild::Never, BuildTrigger::User)
            .await
            .unwrap();

        assert!(matches!(update, super::Update::UpToDate(_)), "{update:?}");
        assert_eq!(
            build_states(db, "newdep", Platform::X86_64).await,
            [BuildState::WaitingForDeps]
        );
        assert_eq!(
            build_states(db, "lib", Platform::X86_64).await,
            [BuildState::Successful, BuildState::Enqueued]
        );
    }

    /// A dependency marked failed is not built, even with no build left.
    #[tokio::test]
    async fn an_update_leaves_a_failed_dependency_unbuilt() {
        let NewDep {
            db,
            services,
            parent,
            ..
        } = &new_dep().await;
        crate::package::add::insert_dependency(services, parent, "newdep")
            .await
            .unwrap();
        let mut newdep = Packages::find()
            .filter(packages::Column::Name.eq("newdep"))
            .one(db)
            .await
            .unwrap()
            .unwrap()
            .into_active_model();
        newdep.status = Set(BuildState::Failed);
        newdep.update(db).await.unwrap();
        build(parent).version("1.0.0-1").insert(db).await;

        let update = package_update(services, parent.clone(), Rebuild::Never, BuildTrigger::User)
            .await
            .unwrap();

        assert!(matches!(update, super::Update::UpToDate(_)), "{update:?}");
        assert_eq!(build_states(db, "newdep", Platform::X86_64).await, []);
        assert_eq!(
            build_states(db, "lib", Platform::X86_64).await,
            [BuildState::Successful]
        );
    }

    /// The setup reads `git-parent` while its source declares `mydep`. Then a
    /// restore replaces that source with a source that declares nothing, and
    /// syncs the graph from the new source.
    struct ReplacedSource {
        db: DatabaseConnection,
        services: Services,
        /// The row that the setup read before the restore.
        stale: packages::Model,
        _server: MockServer,
        _repos: tempfile::TempDir,
        _old_source: tempfile::TempDir,
        _new_source: tempfile::TempDir,
        _checkouts: tempfile::TempDir,
    }

    async fn replaced_source() -> ReplacedSource {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        let old_source = tempdir().unwrap();
        commit_pkgbuild(
            &Repository::init(old_source.path()).unwrap(),
            "initial",
            "1.0.0",
            &["mydep"],
        );
        let new_source = tempdir().unwrap();
        commit_pkgbuild(
            &Repository::init(new_source.path()).unwrap(),
            "initial",
            "1.0.0",
            &[],
        );
        let TwoProviders { parent, .. } = two_providers_of_one_name(&db, old_source.path()).await;
        let checkouts = tempdir().unwrap();
        let services = services(
            &db,
            SnapshotStore::with_checkout_root(checkouts.path().to_path_buf()),
            client,
        );

        // An `Overwrite` restore writes the new source, then syncs its graph.
        let mut restored = parent.clone().into_active_model();
        restored.source_data = Set(packages::SourceData::Git {
            spec: packages::GitSourceSpec {
                url: new_source.path().to_string_lossy().to_string(),
                r#ref: "main".to_string(),
                subfolder: String::new(),
            },
        });
        let restored = restored.update(&db).await.unwrap();
        super::package_resync_dependencies(&services, &restored)
            .await
            .unwrap();

        ReplacedSource {
            db,
            services,
            stale: parent,
            _server: server,
            _repos,
            _old_source: old_source,
            _new_source: new_source,
            _checkouts: checkouts,
        }
    }

    /// An update of the stale row commits nothing from the old source. It
    /// adds no edge to `mydep` and queues no build.
    #[tokio::test]
    async fn an_update_of_a_replaced_source_commits_nothing() {
        let ReplacedSource {
            db,
            services,
            stale,
            ..
        } = &replaced_source().await;

        let error = package_update(services, stale.clone(), Rebuild::Always, BuildTrigger::User)
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("changed during this operation"),
            "{error:#}"
        );
        assert_eq!(Dependencies::find().count(db).await.unwrap(), 0);
        assert_eq!(build_states(db, "git-parent", Platform::X86_64).await, []);
    }

    /// An edit of the stale row also parses the old source. It commits
    /// nothing.
    #[tokio::test]
    async fn an_edit_of_a_replaced_source_commits_nothing() {
        let ReplacedSource {
            db,
            services,
            stale,
            ..
        } = &replaced_source().await;
        let mut proposed = stale.clone();
        proposed.platforms = "x86_64;aarch64".parse().unwrap();

        let error = super::edit_package(services, stale, &proposed)
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("changed during this operation"),
            "{error:#}"
        );
        let current = Packages::find_by_id(stale.id)
            .one(db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.platforms, stale.platforms);
        assert_eq!(Dependencies::find().count(db).await.unwrap(), 0);
    }

    /// The dependencies that a parse of the stale row declares.
    async fn stale_deps(services: &Services, stale: &packages::Model) -> aurcache_deps::PkgDeps {
        crate::package::source_facts::pkg_deps(
            &services.store,
            &stale.source_data,
            stale.patch.as_deref(),
            &stale.platforms,
        )
        .await
        .unwrap()
        .deps
    }

    /// A graph sync from a parse of the stale row adds no edge. The test
    /// calls the sync directly, so the name record cannot refuse first.
    #[tokio::test]
    async fn a_graph_sync_of_a_replaced_source_adds_no_edge() {
        let ReplacedSource {
            db,
            services,
            stale,
            ..
        } = &replaced_source().await;
        let deps = stale_deps(services, stale).await;

        let error = super::sync_dependency_graph(services, stale, &deps)
            .await
            .err()
            .expect("the graph sync must refuse the stale row");

        assert!(
            error.to_string().contains("changed during this operation"),
            "{error:#}"
        );
        assert_eq!(Dependencies::find().count(db).await.unwrap(), 0);
    }

    /// A name record from a parse of the stale row writes nothing.
    #[tokio::test]
    async fn a_name_record_of_a_replaced_source_writes_nothing() {
        let ReplacedSource {
            db,
            services,
            stale,
            ..
        } = &replaced_source().await;
        let deps = stale_deps(services, stale).await;
        let row = || async {
            Packages::find_by_id(stale.id)
                .one(db)
                .await
                .unwrap()
                .unwrap()
        };
        // A stale write would replace the sentinel. `lock_unchanged` does not
        // compare `provides`, so the sentinel does not cause the refusal.
        let mut sentinel = row().await.into_active_model();
        sentinel.provides = Set(Some(JsonList::new(["sentinel"])));
        let before = sentinel.update(db).await.unwrap();

        let error = crate::package::source_facts::record_source_names(db, stale, &deps)
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("changed during this operation"),
            "{error:#}"
        );
        assert_eq!(row().await, before);
    }

    /// The setup reads `git-parent` while its source declares `mydep`, which
    /// no edge records yet.
    struct DeclaresMydep {
        db: DatabaseConnection,
        services: Services,
        /// The row that the setup read.
        stale: packages::Model,
        /// The package that the edge to `mydep` points to.
        by_name: packages::Model,
        _server: MockServer,
        _repos: tempfile::TempDir,
        _source: tempfile::TempDir,
        _checkouts: tempfile::TempDir,
    }

    async fn declares_mydep() -> DeclaresMydep {
        let server = MockServer::start().await;
        let TestClient { client, _repos } =
            client_with_empty_official_repos(format!("{}/rpc/v5", server.uri())).await;
        let db = aurcache_db::testing::memory_db().await;
        let source = tempdir().unwrap();
        commit_pkgbuild(
            &Repository::init(source.path()).unwrap(),
            "initial",
            "1.0.0",
            &["mydep"],
        );
        let TwoProviders {
            parent, by_name, ..
        } = two_providers_of_one_name(&db, source.path()).await;
        let checkouts = tempdir().unwrap();
        let services = services(
            &db,
            SnapshotStore::with_checkout_root(checkouts.path().to_path_buf()),
            client,
        );
        DeclaresMydep {
            db,
            services,
            stale: parent,
            by_name,
            _server: server,
            _repos,
            _source: source,
            _checkouts: checkouts,
        }
    }

    /// `--noprepare` changes no parse, so a resync of the row read before an
    /// edit added it still records the edge. An edit of that row refuses,
    /// because an edit writes all the flags.
    #[tokio::test]
    async fn a_flag_that_keeps_the_checks_refuses_only_an_edit() {
        let DeclaresMydep {
            db,
            services,
            stale,
            by_name,
            ..
        } = &declares_mydep().await;
        let mut edited = stale.clone().into_active_model();
        edited.build_flags = Set(aurcache_db::lists::BuildFlags::new(["--noprepare"]));
        edited.update(db).await.unwrap();

        super::package_resync_dependencies(services, stale)
            .await
            .unwrap();
        let dependees: Vec<i32> = Dependencies::find()
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|edge| edge.dependee_id)
            .collect();
        assert_eq!(dependees, [by_name.id]);

        let mut proposed = stale.clone();
        proposed.platforms = "x86_64;aarch64".parse().unwrap();
        let error = super::edit_package(services, stale, &proposed)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("changed during this operation"),
            "{error:#}"
        );
    }

    /// The platforms decide which architecture-specific dependencies a parse
    /// reads. A graph sync from a parse of the row read before an edit of the
    /// platforms adds no edge.
    #[tokio::test]
    async fn a_graph_sync_after_an_edit_of_the_platforms_adds_no_edge() {
        let DeclaresMydep {
            db,
            services,
            stale,
            ..
        } = &declares_mydep().await;
        let deps = stale_deps(services, stale).await;
        let mut edited = stale.clone().into_active_model();
        edited.platforms = Set("x86_64;aarch64".parse().unwrap());
        edited.update(db).await.unwrap();

        let error = super::sync_dependency_graph(services, stale, &deps)
            .await
            .err()
            .expect("the graph sync must refuse the stale row");

        assert!(
            error.to_string().contains("changed during this operation"),
            "{error:#}"
        );
        assert_eq!(Dependencies::find().count(db).await.unwrap(), 0);
    }
}
