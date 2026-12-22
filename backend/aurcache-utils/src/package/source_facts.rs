//! What a package's source says about it: its dependencies, and the names it
//! is built and provided under.

use crate::publish::names_of;
use crate::snapshot::SnapshotStore;
use alpm_srcinfo::SourceInfoV1;
use anyhow::{Context, anyhow};
use aurcache_common::build_deps::Install;
use aurcache_db::lists::{JsonList, Platforms};
use aurcache_db::packages;
use aurcache_db::packages::SourceData;
use aurcache_db::prelude::Packages;
use aurcache_deps::PkgDeps;
use sea_orm::sea_query::LockType;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DatabaseConnection, EntityTrait,
    QuerySelect,
};

/// A package's parsed `.SRCINFO`, and the dependencies it declares.
pub(crate) struct SourceFacts {
    pub(crate) sourceinfo: SourceInfoV1,
    /// For the platforms the package is built for.
    pub(crate) deps: PkgDeps,
}

/// Read `source`, patched by `patch`, and what it depends on when built for
/// `platforms`.
pub(crate) async fn pkg_deps(
    store: &SnapshotStore,
    source: &SourceData,
    patch: Option<&str>,
    platforms: &Platforms,
) -> anyhow::Result<SourceFacts> {
    let sourceinfo = store
        .sourceinfo(source, patch)
        .await
        .context("Failed to resolve source info")?;
    let deps =
        aurcache_deps::deps_from_srcinfo(&sourceinfo, &crate::constraint::architectures(platforms));
    Ok(SourceFacts { sourceinfo, deps })
}

/// Lock the row of `parsed` in `txn`, and return it.
///
/// Return an error if the row no longer exists. Also return an error if the
/// source, the patch, the platforms or the checks that the build flags run
/// differ from `parsed`. A parse and the dependencies that it resolves read
/// these, so a parse of `parsed` is then stale.
///
/// The lock is `FOR NO KEY UPDATE` on Postgres: unlike `FOR UPDATE`, it lets
/// the foreign-key check of another transaction's new dependency edge go
/// through, so two packages that depend on each other can sync at once.
pub(crate) async fn lock_unchanged<C: ConnectionTrait>(
    txn: &C,
    parsed: &packages::Model,
) -> anyhow::Result<packages::Model> {
    let current = Packages::find_by_id(parsed.id)
        .lock(LockType::NoKeyUpdate)
        .one(txn)
        .await?
        .ok_or_else(|| anyhow!("package {} no longer exists", parsed.name))?;
    let checks = |row: &packages::Model| Install::of(row.build_flags.as_slice()).checks();
    if current.source_data != parsed.source_data
        || current.patch != parsed.patch
        || current.platforms != parsed.platforms
        || checks(&current) != checks(parsed)
    {
        return Err(configuration_changed(&parsed.name));
    }
    Ok(current)
}

/// The error for a package whose configuration changed since an operation
/// read it.
pub(crate) fn configuration_changed(name: &str) -> anyhow::Error {
    anyhow!(
        "the configuration of package {name} changed during this operation. \
         Retry with the current configuration."
    )
}

/// Record on the row of `parsed` the names that `deps` says it builds and
/// provides: a build is published only under those, and a dependency finds the
/// package by them. Record nothing and return an error if another package
/// already builds one of those names, or if [`lock_unchanged`] refuses `parsed`.
///
/// The row's name is the pkgbase, not the name in the `.SRCINFO`. The split
/// names that this records are the names other than the row's name (see
/// [`expected_pkgnames`](crate::publish::expected_pkgnames)). A source can
/// rename its pkgbase, but the row keeps its own name.
pub(crate) async fn record_source_names(
    db: &DatabaseConnection,
    parsed: &packages::Model,
    deps: &PkgDeps,
) -> anyhow::Result<()> {
    let pkgbase = parsed.name.as_str();
    let split_packages = split_packages_json(pkgbase, &deps.pkgnames);
    let txn = aurcache_db::helpers::txn::begin_write(db).await?;
    lock_unchanged(&txn, parsed).await?;
    packages::ActiveModel {
        id: Set(parsed.id),
        split_packages: Set(split_packages.clone()),
        provides: Set(provides_json(&deps.provides)),
        ..Default::default()
    }
    .update(&txn)
    .await?;
    let names = names_of(pkgbase, split_packages.as_ref());
    crate::publish::ensure_names_free(&txn, parsed.id, &names, crate::publish::Retry::Update)
        .await?;
    txn.commit().await?;
    Ok(())
}

/// The `split_packages` column for a package `pkgbase` building `pkgnames`:
/// `None` when it builds only itself.
pub(crate) fn split_packages_json(pkgbase: &str, pkgnames: &[String]) -> Option<JsonList> {
    if pkgnames.len() <= 1 && pkgnames.first().is_none_or(|name| name == pkgbase) {
        return None;
    }
    Some(JsonList::new(pkgnames.iter().cloned()))
}

/// The `provides` column for a package providing `provides`.
pub(crate) fn provides_json(provides: &[String]) -> Option<JsonList> {
    (!provides.is_empty()).then(|| JsonList::new(provides.iter().cloned()))
}

#[cfg(test)]
mod tests {
    use super::split_packages_json;

    /// A source whose pkgbase is not the row's name still records what it
    /// builds: the row's name alone would not admit any of it.
    #[test]
    fn a_renamed_pkgbase_records_its_names() {
        let pkgnames = vec!["bar".to_string()];
        assert_eq!(
            split_packages_json("foo", &pkgnames).map(|names| names.to_string()),
            Some(r#"["bar"]"#.to_string())
        );
        assert_eq!(split_packages_json("bar", &pkgnames), None);
    }
}
