//! Orphans: dependency-only packages that no directly requested package
//! reaches any more.
//!
//! A graph change marks them with `orphaned_at` rather than deleting them, so
//! that undoing the change finds them still built, and [`sweep`] deletes what
//! has stayed orphaned for the grace period. Deletion is only ever decided
//! from reachability over the whole graph, and [`package_delete`] refuses a
//! package that is directly requested or that something outside its set
//! needs, so a mark that is cleared late never makes the sweep delete a
//! needed package.

use crate::package::delete::package_delete;
use crate::repository::Repository;
use crate::snapshot::SnapshotStore;
use aurcache_activitylog::events::Event;
use aurcache_db::helpers::time::now_secs;
use aurcache_db::prelude::{Dependencies, Packages};
use aurcache_db::{dependencies, packages};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, FromQueryResult, QueryFilter, QuerySelect,
};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// A package, as far as reachability is concerned.
#[derive(FromQueryResult)]
struct Node {
    id: i32,
    directly_requested: bool,
    orphaned_at: Option<i64>,
}

/// Every package and dependency link, read at one point in time.
pub(crate) struct Graph {
    nodes: Vec<Node>,
    /// Dependent -> the packages it needs.
    dependees: HashMap<i32, Vec<i32>>,
    /// What the directly requested packages reach, themselves included.
    needed: HashSet<i32>,
}

impl Graph {
    pub(crate) async fn load(db: &DatabaseConnection) -> Result<Self, DbErr> {
        let nodes = Packages::find()
            .select_only()
            .column(packages::Column::Id)
            .column(packages::Column::DirectlyRequested)
            .column(packages::Column::OrphanedAt)
            .into_model::<Node>()
            .all(db)
            .await?;
        let mut dependees: HashMap<i32, Vec<i32>> = HashMap::new();
        for (dependent, dependee) in Dependencies::find()
            .select_only()
            .column(dependencies::Column::DependentId)
            .column(dependencies::Column::DependeeId)
            .into_tuple::<(i32, i32)>()
            .all(db)
            .await?
        {
            dependees.entry(dependent).or_default().push(dependee);
        }
        let mut graph = Self {
            nodes,
            dependees,
            needed: HashSet::new(),
        };
        graph.needed = graph.reachable_from(
            graph
                .nodes
                .iter()
                .filter(|node| node.directly_requested)
                .map(|node| node.id),
        );
        Ok(graph)
    }

    /// What the directly requested packages reach, themselves included.
    pub(crate) fn needed(&self) -> &HashSet<i32> {
        &self.needed
    }

    /// The roots plus everything they need, transitively. Cycle-safe: an id is
    /// expanded once.
    pub(crate) fn reachable_from(&self, roots: impl IntoIterator<Item = i32>) -> HashSet<i32> {
        let mut seen = HashSet::new();
        let mut queue: Vec<i32> = roots.into_iter().collect();
        while let Some(pkg_id) = queue.pop() {
            if !seen.insert(pkg_id) {
                continue;
            }
            if let Some(deps) = self.dependees.get(&pkg_id) {
                queue.extend(deps.iter().copied());
            }
        }
        seen
    }

    /// The members of `leaving` that no package outside it reaches.
    ///
    /// The set is closed under its dependents, which is what [`package_delete`]
    /// accepts in one go: a chain or a cycle goes together, and a member that
    /// a staying package still needs is left out rather than having the whole
    /// set refused.
    pub(crate) fn unheld(&self, leaving: &HashSet<i32>) -> HashSet<i32> {
        self.unheld_by(leaving, self.nodes.iter().map(|node| node.id))
    }

    /// The members of `leaving` that no orphan outside it reaches.
    ///
    /// Only an orphan or an unmarked package that nothing needs, such as a
    /// leaked cycle, can reach an unneeded package. The second is not
    /// counted: a member that it holds stays in the set, for
    /// [`package_delete`] to refuse.
    pub(crate) fn unheld_by_orphans(&self, leaving: &HashSet<i32>) -> HashSet<i32> {
        self.unheld_by(leaving, self.orphans().map(|node| node.id))
    }

    fn unheld_by(
        &self,
        leaving: &HashSet<i32>,
        holders: impl Iterator<Item = i32>,
    ) -> HashSet<i32> {
        let held = self.reachable_from(holders.filter(|id| !leaving.contains(id)));
        leaving.difference(&held).copied().collect()
    }

    /// Marked packages that no requested package reaches.
    fn orphans(&self) -> impl Iterator<Item = &Node> {
        self.nodes
            .iter()
            .filter(|node| node.orphaned_at.is_some() && !self.needed.contains(&node.id))
    }
}

/// Mark `ids` orphaned since `now` (Unix seconds), leaving a package already
/// marked at its earlier time: its grace runs from when it was first dropped.
pub(crate) async fn mark(
    db: &DatabaseConnection,
    ids: &HashSet<i32>,
    now: i64,
) -> Result<(), DbErr> {
    if ids.is_empty() {
        return Ok(());
    }
    Packages::update_many()
        .col_expr(packages::Column::OrphanedAt, Expr::value(now))
        .filter(packages::Column::Id.is_in(ids.iter().copied()))
        .filter(packages::Column::OrphanedAt.is_null())
        .exec(db)
        .await?;
    Ok(())
}

/// Clear the mark on every marked package that a requested package reaches;
/// returns how many there were.
///
/// The one rule for needing an orphan again, however it was linked or
/// requested, and transitive: what an orphan taken back needs is taken back
/// with it.
pub(crate) async fn take_back(db: &DatabaseConnection, graph: &Graph) -> Result<usize, DbErr> {
    let ids: Vec<i32> = graph
        .nodes
        .iter()
        .filter(|node| node.orphaned_at.is_some() && graph.needed.contains(&node.id))
        .map(|node| node.id)
        .collect();
    if ids.is_empty() {
        return Ok(0);
    }
    Packages::update_many()
        .col_expr(
            packages::Column::OrphanedAt,
            Expr::value(Option::<i64>::None),
        )
        .filter(packages::Column::Id.is_in(ids.iter().copied()))
        .exec(db)
        .await?;
    Ok(ids.len())
}

/// What [`sweep`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// Packages deleted, having stayed orphaned for the whole grace period.
    pub deleted: usize,
    /// Marked packages that a requested package needs again, and that are no
    /// longer marked.
    pub needed_again: usize,
}

/// One pass of the orphan sweep: take back the orphans that are needed again,
/// mark what only orphans need, and delete the orphans whose grace is over.
pub async fn sweep(
    db: &DatabaseConnection,
    store: &SnapshotStore,
    repo: &Repository,
    grace: Duration,
) -> anyhow::Result<Swept> {
    let graph = Graph::load(db).await?;
    let needed_again = take_back(db, &graph).await?;
    let now = now_secs();
    mark_held_by_orphans(db, &graph, now).await?;
    let cutoff = now.saturating_sub(i64::try_from(grace.as_secs()).unwrap_or(i64::MAX));
    let deleted = delete_expired(db, store, repo, &graph, cutoff).await?;
    Ok(Swept {
        deleted,
        needed_again,
    })
}

/// Mark, from `now`, what orphans reach and no requested package does.
///
/// A path that links an orphan's own dependencies, such as updating the
/// orphan by hand, marks nothing; without this they would be left behind,
/// unmarked and unneeded, once the orphan goes. Only what an orphan reaches is
/// marked: a row that an add, an update or a restore has inserted but not
/// linked yet is reachable from nothing, and is not the sweep's to judge.
async fn mark_held_by_orphans(
    db: &DatabaseConnection,
    graph: &Graph,
    now: i64,
) -> Result<(), DbErr> {
    let held = graph.reachable_from(graph.orphans().map(|node| node.id));
    let unneeded = held.difference(&graph.needed).copied().collect();
    mark(db, &unneeded, now).await
}

/// Delete, in one [`package_delete`], the orphans marked at or before `cutoff`
/// (Unix seconds) that no staying package reaches; returns how many.
///
/// An orphan still within its grace, or a package with no mark, keeps what it
/// needs. Each deletion is a `PackageDeleted` entry in the activity log.
async fn delete_expired(
    db: &DatabaseConnection,
    store: &SnapshotStore,
    repo: &Repository,
    graph: &Graph,
    cutoff: i64,
) -> anyhow::Result<usize> {
    let expired: HashSet<i32> = graph
        .orphans()
        .filter(|node| node.orphaned_at.is_some_and(|at| at <= cutoff))
        .map(|node| node.id)
        .collect();
    let doomed: Vec<i32> = graph.unheld(&expired).into_iter().collect();
    let deleted = package_delete(db, store, repo, &doomed).await?;
    for name in &deleted {
        repo.log().emit(Event::PackageDeleted {
            pkg: name.as_str().into(),
        });
    }
    Ok(deleted.len())
}
