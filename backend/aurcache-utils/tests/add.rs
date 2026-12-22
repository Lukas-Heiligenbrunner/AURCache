#[path = "../test_support/git.rs"]
mod test_git;

use aurcache_activitylog::activity_utils::ActivityLog;
use aurcache_common::build_state::BuildState;
use aurcache_db::lists::{BuildFlags, JsonList};
use aurcache_db::packages::SourceData;
use aurcache_db::prelude::{Dependencies, Packages};
use aurcache_db::{builds, dependencies, packages};
use aurcache_deps::AurClient;
use aurcache_utils::constraint::satisfies_constraint;
use aurcache_utils::package::enqueue::enqueue_missing_buildable_packages;
use flate2::{Compression, write::GzEncoder};
use pacman_mirrors::platforms::Platform;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    Set, TryIntoModel,
};
use serde_json::json;
use std::fs::{self};
use std::path::Path;
use tar::{Builder, Header};
use tempfile::TempDir;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};

use aurcache_utils::package::add::package_add;
use aurcache_utils::package::update::edit_package;
use aurcache_utils::services::Services;
use aurcache_utils::snapshot::SnapshotStore;
use std::sync::Arc;

// -----------------------------------------------------------------------
// Test helpers
// -----------------------------------------------------------------------

struct TestEnv {
    db: DatabaseConnection,
    server: MockServer,
    client: Arc<AurClient>,
    _repo_dir: TempDir,
    _official_dir: TempDir,
    repo_root: std::path::PathBuf,
    official_cache_dir: std::path::PathBuf,
    aur_root: TempDir,
    checkout_dir: TempDir,
}

async fn setup_env() -> TestEnv {
    let server = MockServer::start().await;
    let base_url = server.uri();
    let repo_dir = tempfile::tempdir().expect("failed to create repo tempdir");
    let official_dir = tempfile::tempdir().expect("failed to create official tempdir");
    let repo_root = repo_dir.path().join("repo");
    let mirrorlist_path = official_dir.path().join("mirrorlist");
    let official_cache_dir = official_dir.path().join("cache");
    fs::create_dir_all(repo_root.join("x86_64")).expect("failed to create repo path");
    fs::write(
        &mirrorlist_path,
        format!("Server = {base_url}/$repo/os/$arch/\n"),
    )
    .expect("failed to write mirrorlist");
    fs::create_dir_all(&official_cache_dir).expect("failed to create official cache dir");
    seed_official_repo_cache_empty(&official_cache_dir);

    let client = Arc::new(AurClient::with_urls_and_paths(
        format!("{base_url}/rpc/v5"),
        mirrorlist_path,
        official_cache_dir.clone(),
    ));
    // What the server does at startup. The seeded cache is fresh, so this
    // reads it rather than fetching: "the official repositories hold nothing"
    // as opposed to "they could not be read", which resolution refuses to
    // answer.
    client
        .official
        .refresh()
        .await
        .expect("a seeded cache needs no mirror");

    let db = aurcache_db::testing::memory_db().await;

    let aur_root = tempfile::tempdir().expect("failed to create aur root tempdir");
    let checkout_dir = tempfile::tempdir().expect("failed to create checkout tempdir");

    TestEnv {
        db,
        server,
        client,
        _repo_dir: repo_dir,
        _official_dir: official_dir,
        repo_root,
        official_cache_dir,
        aur_root,
        checkout_dir,
    }
}

async fn mock_rpc_info(server: &MockServer, pkgbase: &str, result: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", pkgbase))
        .respond_with(ResponseTemplate::new(200).set_body_json(multiinfo_json(&[result])))
        .mount(server)
        .await;
}

fn make_srcinfo(pkgbase: &str, version: &str, depends: &[&str]) -> String {
    let deps = depends
        .iter()
        .map(|d| format!("    depends = {d}\n"))
        .collect::<String>();
    format!(
        "pkgbase = {pkgbase}\n\
         pkgver = {version}\n\
         pkgrel = 1\n\
         arch = x86_64\n\
         {deps}\
         pkgname = {pkgbase}\n"
    )
}

fn create_aur_git_repo_with_provides(
    aur_root: &Path,
    pkgbase: &str,
    version: &str,
    depends: &[&str],
    provides: &[&str],
) {
    let repo_path = aur_root.join(format!("{pkgbase}.git"));
    let repo = git2::Repository::init(&repo_path).expect("failed to init aur git repo");

    let mut srcinfo = format!(
        "pkgbase = {pkgbase}\n\
         pkgver = {version}\n\
         pkgrel = 1\n\
         arch = x86_64\n"
    );
    for dep in depends {
        srcinfo.push_str(&format!("    depends = {dep}\n"));
    }
    for prov in provides {
        srcinfo.push_str(&format!("    provides = {prov}\n"));
    }
    srcinfo.push_str(&format!("    pkgname = {pkgbase}\n"));

    let depends_arr = depends
        .iter()
        .map(|dep| format!("'{dep}'"))
        .collect::<Vec<_>>()
        .join(" ");
    let provides_arr = provides
        .iter()
        .map(|p| format!("'{p}'"))
        .collect::<Vec<_>>()
        .join(" ");
    let pkgbuild = format!(
        "pkgname={pkgbase}\npkgver={version}\npkgrel=1\narch=('x86_64')\ndepends=({depends_arr})\nprovides=({provides_arr})\nsource=()\nsha256sums=()\npackage() {{\n  :\n}}\n"
    );

    fs::write(repo_path.join("PKGBUILD"), pkgbuild).unwrap();
    fs::write(repo_path.join(".SRCINFO"), srcinfo).unwrap();

    let mut index = repo.index().unwrap();
    index.add_path(Path::new("PKGBUILD")).unwrap();
    index.add_path(Path::new(".SRCINFO")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    let sig = git2::Signature::now("Test", "test@example.com").unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();
}

fn create_aur_git_repo(aur_root: &Path, pkgbase: &str, version: &str, depends: &[&str]) {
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

    test_git::create_repo(
        &repo_path,
        &[("PKGBUILD", &pkgbuild), (".SRCINFO", &srcinfo)],
    );
}

fn seed_official_repo_cache_empty(cache_dir: &Path) {
    for repo_name in ["core", "extra", "multilib"] {
        fs::write(
            cache_dir.join(format!("{repo_name}.db.tar.gz")),
            repo_archive_bytes(&[]),
        )
        .expect("failed to seed official repo cache");
    }
}

/// Serve `repo_name`'s database holding `packages`, as `(name, version,
/// provides)`.
///
/// The version is spelled out per package because resolution checks it: a
/// repository entry only answers a dependency whose constraint it actually
/// satisfies, so a fixture that wants to *be* the answer has to be new enough
/// to qualify.
/// Write AURCache's own `repo.db.tar.gz` for x86_64, as if these packages had
/// been built.
fn write_local_repo_db(env: &TestEnv, packages: &[(&str, &str, Vec<&str>)]) {
    let platform_repo = env.repo_root.join("x86_64");
    fs::create_dir_all(&platform_repo).expect("failed to create platform repo dir");
    fs::write(
        platform_repo.join("repo.db.tar.gz"),
        repo_archive_bytes(
            &packages
                .iter()
                .map(|(name, version, provides)| {
                    (
                        (*name).to_string(),
                        (*version).to_string(),
                        provides.clone(),
                    )
                })
                .collect::<Vec<_>>(),
        ),
    )
    .expect("failed to write local repo db");
}

async fn mock_official_repo_db(
    server: &MockServer,
    repo_name: &str,
    packages: Vec<(&str, &str, Vec<&str>)>,
) {
    let bytes = repo_archive_bytes(
        &packages
            .into_iter()
            .map(|(name, version, provides)| (name.to_string(), version.to_string(), provides))
            .collect::<Vec<_>>(),
    );
    Mock::given(method("GET"))
        .and(path(format!("/{repo_name}/os/x86_64/{repo_name}.db")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
        .mount(server)
        .await;
}

fn repo_archive_bytes(packages: &[(String, String, Vec<&str>)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let encoder = GzEncoder::new(&mut bytes, Compression::default());
    let mut builder = Builder::new(encoder);
    for (name, version, provides) in packages {
        let dir_name = format!("{name}-{version}");
        append_tar_dir(&mut builder, &dir_name);
        append_tar_file(
            &mut builder,
            &format!("{dir_name}/desc"),
            &repo_desc(name, version, provides),
        );
    }
    builder.finish().expect("failed to finalize repo archive");
    drop(builder);
    bytes
}

fn append_tar_dir<W: std::io::Write>(builder: &mut Builder<W>, path: &str) {
    let mut header = Header::new_gnu();
    header.set_path(path).expect("invalid dir path");
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(0o755);
    header.set_size(0);
    header.set_cksum();
    builder
        .append(&header, std::io::empty())
        .expect("failed to append dir");
}

fn append_tar_file<W: std::io::Write>(builder: &mut Builder<W>, path: &str, content: &str) {
    let mut header = Header::new_gnu();
    header.set_path(path).expect("invalid file path");
    header.set_mode(0o644);
    header.set_size(content.len() as u64);
    header.set_cksum();
    builder
        .append(&header, content.as_bytes())
        .expect("failed to append file");
}

fn repo_desc(name: &str, version: &str, provides: &[&str]) -> String {
    let mut desc = format!(
        "%FILENAME%\n{name}-{version}-x86_64.pkg.tar.zst\n\n\
         %NAME%\n{name}\n\n\
         %BASE%\n{name}\n\n\
         %VERSION%\n{version}\n\n\
         %DESC%\n{name}\n\n\
         %CSIZE%\n1\n\n\
         %ISIZE%\n1\n\n\
         %SHA256SUM%\n0000000000000000000000000000000000000000000000000000000000000000\n\n\
         %ARCH%\nx86_64\n\n\
         %BUILDDATE%\n1\n\n\
         %PACKAGER%\nTest <test@example.com>\n\n"
    );
    if !provides.is_empty() {
        desc.push_str("%PROVIDES%\n");
        desc.push_str(&provides.join("\n"));
        desc.push_str("\n\n");
    }
    desc
}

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

fn multiinfo_json(results: &[serde_json::Value]) -> serde_json::Value {
    json!({
        "type": "multiinfo",
        "resultcount": results.len(),
        "results": results,
    })
}

/// The services a test drives, over its mock AUR and local git sources.
fn services(env: &TestEnv) -> Services {
    let store = SnapshotStore::with_checkout_root_and_aur_base(
        env.checkout_dir.path().to_path_buf(),
        env.aur_root.path().to_string_lossy().to_string(),
    );
    Services {
        db: env.db.clone(),
        store: Arc::new(store),
        client: env.client.clone(),
        repo: Arc::new(aurcache_utils::repository::Repository::new(
            tempfile::tempdir().unwrap().keep(),
        )),
        activity: ActivityLog::discarding(),
    }
}

async fn add_pkg_via_rpc(env: &TestEnv, name: &str) -> anyhow::Result<String> {
    package_add(
        &services(env),
        None,
        None,
        SourceData::Aur {
            name: name.to_string(),
        },
        None,
    )
    .await
    .map_err(Into::into)
}

/// Serve `tested-pkg`, whose `check()` needs the AUR package `test-runner`.
/// The add reads that from its `.SRCINFO`, not from the RPC answer.
async fn serve_tested_pkg(env: &TestEnv) {
    mock_rpc_info(
        &env.server,
        "tested-pkg",
        rpc_deps_json("tested-pkg", "tested-pkg", &[], &[], "1.0.0"),
    )
    .await;
    let srcinfo = "pkgbase = tested-pkg\n\
         pkgver = 1.0.0\n\
         pkgrel = 1\n\
         arch = x86_64\n\
         checkdepends = test-runner\n\
         pkgname = tested-pkg\n";
    let pkgbuild = "pkgname=tested-pkg\npkgver=1.0.0\npkgrel=1\narch=('x86_64')\n\
         checkdepends=('test-runner')\nsource=()\nsha256sums=()\npackage() {\n  :\n}\n";
    test_git::create_repo(
        &env.aur_root.path().join("tested-pkg.git"),
        &[("PKGBUILD", pkgbuild), (".SRCINFO", srcinfo)],
    );
    mock_rpc_info(
        &env.server,
        "test-runner",
        rpc_deps_json("test-runner", "test-runner", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "test-runner", "1.0.0", &[]);
}

/// Add `tested-pkg` with `flags`, and return its row.
async fn add_tested_pkg(env: &TestEnv, flags: &[&str]) -> packages::Model {
    package_add(
        &services(env),
        None,
        Some(flags.iter().map(ToString::to_string).collect()),
        SourceData::Aur {
            name: "tested-pkg".to_string(),
        },
        None,
    )
    .await
    .unwrap();
    find_package(env, "tested-pkg").await.unwrap()
}

/// The states of package `pkg_id`'s builds.
async fn build_states(env: &TestEnv, pkg_id: i32) -> Vec<BuildState> {
    builds::Entity::find()
        .filter(builds::Column::PkgId.eq(pkg_id))
        .all(&env.db)
        .await
        .unwrap()
        .into_iter()
        .map(|build| build.status)
        .collect()
}

async fn find_package(env: &TestEnv, name: &str) -> Option<packages::Model> {
    Packages::find()
        .filter(packages::Column::Name.eq(name))
        .one(&env.db)
        .await
        .unwrap()
}

// -----------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------

#[tokio::test]
async fn scenario_a_no_aur_deps() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "no-deps-pkg",
        rpc_deps_json("no-deps-pkg", "no-deps-pkg", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "no-deps-pkg", "1.0.0", &[]);

    let result = add_pkg_via_rpc(&env, "no-deps-pkg").await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), "no-deps-pkg");

    let pkg = Packages::find()
        .filter(packages::Column::Name.eq("no-deps-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("package should exist");
    assert!(pkg.directly_requested, "directly_requested should be true");
    assert_eq!(pkg.status, BuildState::Enqueued);
    assert_eq!(pkg.upstream_version, Some("1.0.0-1".to_string()));

    let dep_count = Dependencies::find().count(&env.db).await.unwrap();
    assert_eq!(dep_count, 0, "dependencies table should be empty");
}

/// A package is refused when another package already builds its name, and
/// nothing is added.
#[tokio::test]
async fn adding_a_name_another_package_builds_is_refused() {
    let env = setup_env().await;
    mock_rpc_info(
        &env.server,
        "no-deps-pkg",
        rpc_deps_json("no-deps-pkg", "no-deps-pkg", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "no-deps-pkg", "1.0.0", &[]);
    aurcache_db::testing::package("other")
        .with(|row| {
            row.split_packages = Set(Some(JsonList::new(["other", "no-deps-pkg"])));
        })
        .insert(&env.db)
        .await;

    let err = add_pkg_via_rpc(&env, "no-deps-pkg").await.unwrap_err();

    assert!(
        format!("{err:#}").contains("'no-deps-pkg' is already built by package 'other'"),
        "{err:#}"
    );
    assert!(
        format!("{err:#}").contains("then add 'no-deps-pkg' again."),
        "{err:#}"
    );
    assert_eq!(Packages::find().count(&env.db).await.unwrap(), 1);
}

#[tokio::test]
async fn scenario_b_one_aur_dep() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "parent-pkg",
        rpc_deps_json("parent-pkg", "parent-pkg", &["child-pkg"], &[], "2.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "parent-pkg", "2.0.0", &["child-pkg"]);

    mock_rpc_info(
        &env.server,
        "child-pkg",
        rpc_deps_json("child-pkg", "child-pkg", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "child-pkg", "1.0.0", &[]);

    let result = add_pkg_via_rpc(&env, "parent-pkg").await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(result.unwrap(), "parent-pkg");

    let child = Packages::find()
        .filter(packages::Column::Name.eq("child-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("child package should exist");
    assert!(!child.directly_requested, "child is not directly requested");

    let parent = Packages::find()
        .filter(packages::Column::Name.eq("parent-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("parent package should exist");
    assert!(
        parent.directly_requested,
        "parent should be directly requested"
    );

    let dep = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent.id))
        .filter(dependencies::Column::DependeeId.eq(child.id))
        .one(&env.db)
        .await
        .unwrap()
        .expect("dependency row should exist");
    assert_eq!(dep.version_constraint, "");

    let parent_builds = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(parent.id))
        .all(&env.db)
        .await
        .unwrap();
    assert_eq!(
        parent_builds.len(),
        1,
        "parent should have a WAITING_FOR_DEPS build"
    );
    assert_eq!(
        parent_builds[0].status,
        BuildState::WaitingForDeps,
        "parent build should be in WAITING_FOR_DEPS state"
    );
}

#[tokio::test]
async fn scenario_c_cascade_after_dep_build() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "parent-pkg",
        rpc_deps_json("parent-pkg", "parent-pkg", &["child-pkg"], &[], "2.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "parent-pkg", "2.0.0", &["child-pkg"]);
    mock_rpc_info(
        &env.server,
        "child-pkg",
        rpc_deps_json("child-pkg", "child-pkg", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "child-pkg", "1.0.0", &[]);

    let result = add_pkg_via_rpc(&env, "parent-pkg").await;
    assert!(result.is_ok(), "{result:?}");

    let child = Packages::find()
        .filter(packages::Column::Name.eq("child-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .unwrap();

    let child_build = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(child.id))
        .one(&env.db)
        .await
        .unwrap()
        .expect("child should have a build record from trigger_initial_builds");
    let mut build_active: builds::ActiveModel = child_build.into();
    build_active.status = Set(BuildState::Successful);
    build_active.save(&env.db).await.unwrap();

    let parent = Packages::find()
        .filter(packages::Column::Name.eq("parent-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .unwrap();

    let dep_count = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent.id))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(dep_count, 1, "parent should still have one dependency");

    let child_build = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(child.id))
        .one(&env.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        child_build.status,
        BuildState::Successful,
        "child build should be successful"
    );

    let parent_build_count = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(parent.id))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(
        parent_build_count, 1,
        "parent should have a WAITING_FOR_DEPS build"
    );
    let parent_build = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(parent.id))
        .one(&env.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        parent_build.status,
        BuildState::WaitingForDeps,
        "parent build should still be WAITING_FOR_DEPS (not promoted by enqueue_missing_buildable_packages yet)"
    );
}

#[tokio::test]
async fn scenario_d_make_dep_only() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "build-tool",
        rpc_deps_json("build-tool", "build-tool", &[], &["make-env-pkg"], "3.0.0"),
    )
    .await;
    create_aur_git_repo(
        env.aur_root.path(),
        "build-tool",
        "3.0.0",
        &["make-env-pkg"],
    );
    mock_rpc_info(
        &env.server,
        "make-env-pkg",
        rpc_deps_json("make-env-pkg", "make-env-pkg", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "make-env-pkg", "1.0.0", &[]);

    let result = add_pkg_via_rpc(&env, "build-tool").await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), "build-tool");

    let dep_pkg = Packages::find()
        .filter(packages::Column::Name.eq("make-env-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("make-env-pkg should exist");
    assert!(!dep_pkg.directly_requested);

    let tool = Packages::find()
        .filter(packages::Column::Name.eq("build-tool"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("build-tool should exist");

    let dep = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(tool.id))
        .one(&env.db)
        .await
        .unwrap()
        .expect("dependency row should exist");
    assert_eq!(
        dep.dependee_id, dep_pkg.id,
        "build-tool should depend on make-env-pkg"
    );
}

/// A package whose `check()` needs an AUR package waits for it, since its
/// build installs `checkdepends` from the repository.
#[tokio::test]
async fn an_aur_check_dependency_is_waited_for() {
    let env = setup_env().await;
    serve_tested_pkg(&env).await;

    let result = add_pkg_via_rpc(&env, "tested-pkg").await;
    assert_eq!(result.unwrap(), "tested-pkg");

    let runner = find_package(&env, "test-runner")
        .await
        .expect("test-runner should be added");
    let tested = find_package(&env, "tested-pkg").await.unwrap();
    Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(tested.id))
        .filter(dependencies::Column::DependeeId.eq(runner.id))
        .one(&env.db)
        .await
        .unwrap()
        .expect("tested-pkg should depend on test-runner");
    assert_eq!(
        build_states(&env, tested.id).await,
        [BuildState::WaitingForDeps]
    );
}

/// A build with `--nocheck` or `--nodeps` installs no `checkdepends`, so it
/// needs none built.
#[tokio::test]
async fn skipping_checks_needs_no_check_dependency() {
    for flag in ["--nocheck", "--nodeps"] {
        let env = setup_env().await;
        serve_tested_pkg(&env).await;

        add_tested_pkg(&env, &[flag]).await;

        assert!(find_package(&env, "test-runner").await.is_none(), "{flag}");
        assert_eq!(
            Dependencies::find().count(&env.db).await.unwrap(),
            0,
            "{flag}"
        );
    }
}

/// Turning `--nocheck` on drops the edge to a check dependency, so the build
/// that waited on it can start.
#[tokio::test]
async fn setting_nocheck_drops_the_check_dependency() {
    let env = setup_env().await;
    serve_tested_pkg(&env).await;
    let tested = add_tested_pkg(&env, &[]).await;
    assert_eq!(Dependencies::find().count(&env.db).await.unwrap(), 1);

    let mut proposed = tested.clone();
    proposed.build_flags = BuildFlags::new(["--nocheck"]);
    edit_package(&services(&env), &tested, &proposed)
        .await
        .unwrap();

    assert_eq!(Dependencies::find().count(&env.db).await.unwrap(), 0);
    assert_eq!(build_states(&env, tested.id).await, [BuildState::Enqueued]);
}

/// Turning `--nocheck` off adds the edge to a check dependency and builds it.
#[tokio::test]
async fn clearing_nocheck_builds_the_check_dependency() {
    let env = setup_env().await;
    serve_tested_pkg(&env).await;
    let tested = add_tested_pkg(&env, &["--nocheck"]).await;

    let mut proposed = tested.clone();
    proposed.build_flags = BuildFlags::default();
    edit_package(&services(&env), &tested, &proposed)
        .await
        .unwrap();

    let runner = find_package(&env, "test-runner")
        .await
        .expect("test-runner should be added");
    assert_eq!(Dependencies::find().count(&env.db).await.unwrap(), 1);
    assert_eq!(build_states(&env, runner.id).await, [BuildState::Enqueued]);
    assert_eq!(
        build_states(&env, tested.id).await,
        [BuildState::WaitingForDeps]
    );
}

/// Turn `--nocheck` on for `tested`, which leaves `test-runner` orphaned.
async fn set_nocheck(env: &TestEnv, tested: &packages::Model) -> packages::Model {
    let mut proposed = tested.clone();
    proposed.build_flags = BuildFlags::new(["--nocheck"]);
    edit_package(&services(env), tested, &proposed)
        .await
        .unwrap();
    find_package(env, "tested-pkg").await.unwrap()
}

/// Turning `--nocheck` on and off again is undone without a rebuild: the
/// check dependency it dropped is kept, marked orphaned, and turning it off
/// links the same package again and clears the mark.
#[tokio::test]
async fn toggling_nocheck_back_takes_the_check_dependency_back() {
    let env = setup_env().await;
    serve_tested_pkg(&env).await;
    let tested = add_tested_pkg(&env, &[]).await;
    let runner = find_package(&env, "test-runner").await.unwrap();
    let tested = set_nocheck(&env, &tested).await;

    let orphan = find_package(&env, "test-runner")
        .await
        .expect("kept for the orphan grace");
    assert!(orphan.orphaned_at.is_some());

    let mut proposed = tested.clone();
    proposed.build_flags = BuildFlags::default();
    edit_package(&services(&env), &tested, &proposed)
        .await
        .unwrap();

    let taken_back = find_package(&env, "test-runner").await.unwrap();
    assert_eq!(taken_back.id, runner.id, "the same package, not a new one");
    assert_eq!(taken_back.orphaned_at, None);
    assert_eq!(
        build_states(&env, runner.id).await,
        [BuildState::Enqueued],
        "no build beyond the one it had"
    );
}

/// A new package that needs an orphaned dependency links the one that is
/// kept, which is then no longer orphaned, and neither is what it needs.
#[tokio::test]
async fn an_add_takes_back_an_orphaned_dependency() {
    let env = setup_env().await;
    serve_tested_pkg(&env).await;
    let tested = add_tested_pkg(&env, &[]).await;
    let runner = find_package(&env, "test-runner").await.unwrap();
    let runner_dep = aurcache_db::testing::package("runner-dep")
        .dependency_only()
        .insert(&env.db)
        .await;
    aurcache_db::testing::depend(&env.db, &runner, &runner_dep, "").await;
    set_nocheck(&env, &tested).await;
    assert!(
        find_package(&env, "runner-dep")
            .await
            .unwrap()
            .orphaned_at
            .is_some()
    );
    mock_rpc_info(
        &env.server,
        "runner-user",
        rpc_deps_json("runner-user", "runner-user", &["test-runner"], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(
        env.aur_root.path(),
        "runner-user",
        "1.0.0",
        &["test-runner"],
    );

    add_pkg_via_rpc(&env, "runner-user").await.unwrap();

    let taken_back = find_package(&env, "test-runner").await.unwrap();
    assert_eq!(taken_back.id, runner.id, "the same package, not a new one");
    assert_eq!(taken_back.orphaned_at, None);
    assert_eq!(build_states(&env, runner.id).await, [BuildState::Enqueued]);
    let dep = find_package(&env, "runner-dep").await.unwrap();
    assert_eq!(
        dep.orphaned_at, None,
        "what the orphan needs comes back too"
    );
}

/// Adding an orphan itself makes it requested, which no orphan is. It is the
/// same package, so a patch made to its source while it was a dependency is
/// still applied.
#[tokio::test]
async fn requesting_an_orphan_takes_it_back_with_its_patch() {
    const PATCH: &str = "--- a/PKGBUILD\n+++ b/PKGBUILD\n@@ -1 +1 @@\n-pkgrel=1\n+pkgrel=2\n";
    let env = setup_env().await;
    serve_tested_pkg(&env).await;
    let tested = add_tested_pkg(&env, &[]).await;
    let runner = find_package(&env, "test-runner").await.unwrap();
    let mut patched: packages::ActiveModel = runner.clone().into();
    patched.patch = Set(Some(PATCH.to_string()));
    patched.update(&env.db).await.unwrap();
    set_nocheck(&env, &tested).await;

    add_pkg_via_rpc(&env, "test-runner").await.unwrap();

    let requested = find_package(&env, "test-runner").await.unwrap();
    assert_eq!(requested.id, runner.id, "the same package, not a new one");
    assert!(requested.directly_requested);
    assert_eq!(requested.orphaned_at, None);
    assert_eq!(requested.patch.as_deref(), Some(PATCH));
}

/// A flag that leaves `check()` as it was changes no dependency, so the edit
/// needs neither the source nor the AUR.
#[tokio::test]
async fn an_unrelated_flag_edit_resolves_nothing() {
    let env = setup_env().await;
    serve_tested_pkg(&env).await;
    let tested = add_tested_pkg(&env, &[]).await;
    env.server.reset().await;
    let unreachable = Services {
        store: Arc::new(SnapshotStore::with_checkout_root_and_aur_base(
            env.checkout_dir.path().join("unreachable"),
            env.aur_root
                .path()
                .join("unreachable")
                .to_string_lossy()
                .to_string(),
        )),
        ..services(&env)
    };

    let mut proposed = tested.clone();
    proposed.build_flags = BuildFlags::new(["--skippgpcheck"]);
    edit_package(&unreachable, &tested, &proposed)
        .await
        .unwrap();

    assert_eq!(Dependencies::find().count(&env.db).await.unwrap(), 1);
}

#[tokio::test]
async fn scenario_e_shared_dep_no_duplicate() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "parent-1",
        rpc_deps_json("parent-1", "parent-1", &["child"], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "parent-1", "1.0.0", &["child"]);
    mock_rpc_info(
        &env.server,
        "child",
        rpc_deps_json("child", "child", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "child", "1.0.0", &[]);

    let result1 = add_pkg_via_rpc(&env, "parent-1").await;
    assert!(result1.is_ok());

    mock_rpc_info(
        &env.server,
        "parent-2",
        rpc_deps_json("parent-2", "parent-2", &["child"], &[], "2.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "parent-2", "2.0.0", &["child"]);

    let result2 = add_pkg_via_rpc(&env, "parent-2").await;
    assert!(result2.is_ok());

    let child_pkgs = Packages::find()
        .filter(packages::Column::Name.eq("child"))
        .all(&env.db)
        .await
        .unwrap();
    assert_eq!(child_pkgs.len(), 1, "child should exist exactly once");

    let parent1 = Packages::find()
        .filter(packages::Column::Name.eq("parent-1"))
        .one(&env.db)
        .await
        .unwrap()
        .unwrap();
    let parent2 = Packages::find()
        .filter(packages::Column::Name.eq("parent-2"))
        .one(&env.db)
        .await
        .unwrap()
        .unwrap();
    let child = &child_pkgs[0];

    let dep1 = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent1.id))
        .filter(dependencies::Column::DependeeId.eq(child.id))
        .one(&env.db)
        .await
        .unwrap()
        .expect("parent-1 -> child dep should exist");
    let dep2 = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent2.id))
        .filter(dependencies::Column::DependeeId.eq(child.id))
        .one(&env.db)
        .await
        .unwrap()
        .expect("parent-2 -> child dep should exist");

    assert_eq!(dep1.dependee_id, child.id);
    assert_eq!(dep2.dependee_id, child.id);

    assert!(parent1.directly_requested);
    assert!(parent2.directly_requested);
    assert!(!child.directly_requested);
}

#[tokio::test]
async fn scenario_f_system_deps_only() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "my-pkg",
        rpc_deps_json("my-pkg", "my-pkg", &["glibc>=2.35"], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "my-pkg", "1.0.0", &["glibc>=2.35"]);

    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", "glibc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(multiinfo_json(&[])))
        .mount(&env.server)
        .await;
    // Removed and re-served, then read back: the official repositories are
    // refreshed on a schedule now, so a test that changes what they hold says
    // when that lands rather than having the next resolution notice.
    fs::remove_file(env.official_cache_dir.join("core.db.tar.gz")).unwrap();
    mock_official_repo_db(&env.server, "core", vec![("glibc", "2.42-1", vec![])]).await;
    env.client.official.refresh().await.unwrap();

    let result = add_pkg_via_rpc(&env, "my-pkg").await;
    assert!(
        result.is_ok(),
        "add should succeed despite system-only deps: {result:?}"
    );
    assert_eq!(result.unwrap(), "my-pkg");

    let pkg = Packages::find()
        .filter(packages::Column::Name.eq("my-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("package should exist");
    assert!(pkg.directly_requested);
    assert_eq!(pkg.status, BuildState::Enqueued);

    let dep_count = Dependencies::find().count(&env.db).await.unwrap();
    assert_eq!(dep_count, 0, "no dependency rows for system packages");
}

#[tokio::test]
async fn scenario_g_split_package_constraints_are_merged_per_pkgbase() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "parent-pkg",
        rpc_deps_json(
            "parent-pkg",
            "parent-pkg",
            &["shared-base>=2.0", "shared-lib>=3.0"],
            &[],
            "1.0.0",
        ),
    )
    .await;
    create_aur_git_repo(
        env.aur_root.path(),
        "parent-pkg",
        "1.0.0",
        &["shared-base>=2.0", "shared-lib>=3.0"],
    );

    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", "shared-base"))
        .and(query_param("arg[]", "shared-lib"))
        .respond_with(ResponseTemplate::new(200).set_body_json(multiinfo_json(&[
            rpc_deps_json("shared-base", "shared-base", &[], &[], "3.0.0"),
            rpc_deps_json("shared-lib", "shared-base", &[], &[], "3.0.0"),
        ])))
        .mount(&env.server)
        .await;

    mock_rpc_info(
        &env.server,
        "shared-base",
        rpc_deps_json("shared-base", "shared-base", &[], &[], "3.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "shared-base", "3.0.0", &[]);

    let result = add_pkg_via_rpc(&env, "parent-pkg").await;
    assert!(result.is_ok(), "{result:?}");

    let parent = Packages::find()
        .filter(packages::Column::Name.eq("parent-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("parent package should exist");
    let shared = Packages::find()
        .filter(packages::Column::Name.eq("shared-base"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("shared dependency package should exist");

    let deps = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent.id))
        .filter(dependencies::Column::DependeeId.eq(shared.id))
        .all(&env.db)
        .await
        .unwrap();
    assert_eq!(
        deps.len(),
        1,
        "split package deps should collapse to one row"
    );

    let constraint = &deps[0].version_constraint;
    assert!(
        satisfies_constraint("3.0.0", constraint),
        "merged constraint should accept the stricter version"
    );
    assert!(
        !satisfies_constraint("2.5.0", constraint),
        "merged constraint should reject versions that only satisfy the weaker bound"
    );
}

#[tokio::test]
async fn scenario_h_provider_dependency_resolves_to_aur_package() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "parent-pkg",
        rpc_deps_json(
            "parent-pkg",
            "parent-pkg",
            &["virtual-dep>=2.0"],
            &[],
            "1.0.0",
        ),
    )
    .await;
    create_aur_git_repo(
        env.aur_root.path(),
        "parent-pkg",
        "1.0.0",
        &["virtual-dep>=2.0"],
    );
    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", "virtual-dep"))
        .respond_with(ResponseTemplate::new(200).set_body_json(multiinfo_json(&[])))
        .mount(&env.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rpc/v5/search/virtual-dep"))
        .and(query_param("by", "provides"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "search",
            "resultcount": 2,
            "results": [
                rpc_deps_json("virtual-provider", "virtual-provider", &[], &[], "2.0.0"),
                rpc_deps_json("zzz-provider", "zzz-provider", &[], &[], "1.0.0")
            ]
        })))
        .mount(&env.server)
        .await;
    mock_rpc_info(
        &env.server,
        "virtual-provider",
        rpc_deps_json("virtual-provider", "virtual-provider", &[], &[], "2.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "virtual-provider", "2.0.0", &[]);

    let result = add_pkg_via_rpc(&env, "parent-pkg").await;
    assert!(result.is_ok(), "{result:?}");

    let parent = Packages::find()
        .filter(packages::Column::Name.eq("parent-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("parent package should exist");
    let provider = Packages::find()
        .filter(packages::Column::Name.eq("virtual-provider"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("provider package should exist");

    let dep = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent.id))
        .filter(dependencies::Column::DependeeId.eq(provider.id))
        .one(&env.db)
        .await
        .unwrap()
        .expect("provider dependency should be linked");
    assert_eq!(dep.version_constraint, ">=2.0");
}

#[tokio::test]
async fn scenario_i_official_provider_prevents_aur_dependency_addition() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "parent-pkg",
        rpc_deps_json("parent-pkg", "parent-pkg", &["virtual-dep"], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "parent-pkg", "1.0.0", &["virtual-dep"]);
    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", "virtual-dep"))
        .respond_with(ResponseTemplate::new(200).set_body_json(multiinfo_json(&[])))
        .mount(&env.server)
        .await;
    // Removed and re-served, then read back: the official repositories are
    // refreshed on a schedule now, so a test that changes what they hold says
    // when that lands rather than having the next resolution notice.
    fs::remove_file(env.official_cache_dir.join("core.db.tar.gz")).unwrap();
    mock_official_repo_db(
        &env.server,
        "core",
        vec![("libglvnd", "1.7.0-1", vec!["virtual-dep"])],
    )
    .await;
    env.client.official.refresh().await.unwrap();

    let result = add_pkg_via_rpc(&env, "parent-pkg").await;
    assert!(result.is_ok(), "{result:?}");

    let parent = Packages::find()
        .filter(packages::Column::Name.eq("parent-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("parent package should exist");

    let dep_count = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent.id))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(
        dep_count, 0,
        "official providers should not create AUR deps"
    );

    let provider_count = Packages::find()
        .filter(packages::Column::Name.eq("virtual-provider"))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(
        provider_count, 0,
        "no AUR provider package should be inserted"
    );
}

#[tokio::test]
async fn scenario_j_local_queued_provider_prevents_aur_dependency_addition() {
    let env = setup_env().await;
    packages::ActiveModel {
        name: Set("local-provider".to_string()),
        status: Set(BuildState::Enqueued),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur {
            name: "local-provider".into(),
        }),
        directly_requested: Set(false),
        split_packages: Set(None),
        provides: Set(Some(r#"["virtual-dep"]"#.parse().unwrap())),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap();

    mock_rpc_info(
        &env.server,
        "parent-pkg",
        rpc_deps_json("parent-pkg", "parent-pkg", &["virtual-dep"], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "parent-pkg", "1.0.0", &["virtual-dep"]);
    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", "virtual-dep"))
        .respond_with(ResponseTemplate::new(200).set_body_json(multiinfo_json(&[])))
        .mount(&env.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rpc/v5/search/virtual-dep"))
        .and(query_param("by", "provides"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "search",
            "resultcount": 1,
            "results": [rpc_deps_json("aur-provider", "aur-provider", &[], &[], "1.0.0")]
        })))
        .mount(&env.server)
        .await;

    let result = add_pkg_via_rpc(&env, "parent-pkg").await;
    assert!(result.is_ok(), "{result:?}");

    let parent = Packages::find()
        .filter(packages::Column::Name.eq("parent-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("parent package should exist");
    let local_provider = Packages::find()
        .filter(packages::Column::Name.eq("local-provider"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("local provider should exist");
    let link = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent.id))
        .filter(dependencies::Column::DependeeId.eq(local_provider.id))
        .one(&env.db)
        .await
        .unwrap();
    assert!(
        link.is_some(),
        "queued local providers should be linked as dependencies"
    );

    let aur_provider_count = Packages::find()
        .filter(packages::Column::Name.eq("aur-provider"))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(
        aur_provider_count, 0,
        "local providers should win over AUR providers"
    );
}

/// The states a package can be left in do not decide whether a dependency on
/// it is real.
///
/// A `Failed` or `WaitingForDeps` row used to be invisible to resolution,
/// which resolved the name a stage later against AURCache's own repository --
/// where a prior successful build's artifact still sits -- and reported it as
/// already available. The dependent then got no dependency link at all, so
/// nothing would ever rebuild it when the dependency was fixed.
#[tokio::test]
async fn scenario_l_settled_states_still_link_as_dependencies() {
    for status in [BuildState::Failed, BuildState::WaitingForDeps] {
        let env = setup_env().await;
        packages::ActiveModel {
            name: Set("local-dep".to_string()),
            status: Set(status),
            out_of_date: Set(false),
            upstream_version: Set(Some("1.0.0".to_string())),
            build_flags: Set(Default::default()),
            platforms: Set("x86_64".parse().unwrap()),
            source_data: Set(SourceData::Aur {
                name: "local-dep".into(),
            }),
            directly_requested: Set(false),
            split_packages: Set(None),
            provides: Set(None),
            ..Default::default()
        }
        .save(&env.db)
        .await
        .unwrap();

        // Its artifact is still in the repository, which is what used to
        // answer for it.
        // Removed and re-served, then read back: the official repositories are
        // refreshed on a schedule now, so a test that changes what they hold says
        // when that lands rather than having the next resolution notice.
        fs::remove_file(env.official_cache_dir.join("core.db.tar.gz")).unwrap();
        mock_official_repo_db(&env.server, "core", vec![]).await;
        env.client.official.refresh().await.unwrap();
        write_local_repo_db(&env, &[("local-dep", "1.0.0-1", vec![])]);

        mock_rpc_info(
            &env.server,
            "parent-pkg",
            rpc_deps_json("parent-pkg", "parent-pkg", &["local-dep"], &[], "1.0.0"),
        )
        .await;
        create_aur_git_repo(env.aur_root.path(), "parent-pkg", "1.0.0", &["local-dep"]);

        let result = add_pkg_via_rpc(&env, "parent-pkg").await;
        assert!(result.is_ok(), "{status:?}: {result:?}");

        let parent = Packages::find()
            .filter(packages::Column::Name.eq("parent-pkg"))
            .one(&env.db)
            .await
            .unwrap()
            .expect("parent package should exist");
        let local_dep = Packages::find()
            .filter(packages::Column::Name.eq("local-dep"))
            .one(&env.db)
            .await
            .unwrap()
            .expect("local dep should exist");

        let link = Dependencies::find()
            .filter(dependencies::Column::DependentId.eq(parent.id))
            .filter(dependencies::Column::DependeeId.eq(local_dep.id))
            .one(&env.db)
            .await
            .unwrap();
        assert!(
            link.is_some(),
            "status {status:?} lost its dependency link to an already-built package"
        );
    }
}

#[tokio::test]
async fn scenario_k_self_resolved_dependency_is_ignored() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "self-base",
        rpc_deps_json("self-base", "self-base", &["self-split>=1.0"], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(
        env.aur_root.path(),
        "self-base",
        "1.0.0",
        &["self-split>=1.0"],
    );
    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", "self-split"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(multiinfo_json(&[rpc_deps_json(
                "self-split",
                "self-base",
                &[],
                &[],
                "1.0.0",
            )])),
        )
        .mount(&env.server)
        .await;

    let result = add_pkg_via_rpc(&env, "self-base").await;
    assert!(result.is_ok(), "{result:?}");

    let pkg = Packages::find()
        .filter(packages::Column::Name.eq("self-base"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("package should exist");

    let dep_count = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(pkg.id))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(dep_count, 0, "self-resolved dependencies should be ignored");

    let pkg_count = Packages::find()
        .filter(packages::Column::Name.eq("self-base"))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(
        pkg_count, 1,
        "self-resolved dependencies should not duplicate the package"
    );
}

#[tokio::test]
async fn scenario_k2_self_provides_dependency_is_ignored() {
    let env = setup_env().await;

    // Package provides virtual-dep (e.g. flutter's dart) and also depends on it.
    // Without checking own provides first, this would be resolved against
    // another provider (e.g. flutter-bin or extra/dart) and create an edge.
    mock_rpc_info(
        &env.server,
        "self-provide-base",
        rpc_deps_json(
            "self-provide-base",
            "self-provide-base",
            &["virtual-dep"],
            &[],
            "1.0.0",
        ),
    )
    .await;
    create_aur_git_repo_with_provides(
        env.aur_root.path(),
        "self-provide-base",
        "1.0.0",
        &["virtual-dep"],
        &["virtual-dep"],
    );
    // Another package provides the same virtual name — the brittle path would
    // pick it when own provides are not checked first.
    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", "virtual-dep"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(multiinfo_json(&[rpc_deps_json(
                "virtual-dep",
                "other-provider",
                &[],
                &[],
                "1.0.0",
            )])),
        )
        .mount(&env.server)
        .await;
    // Search path for provides — would return other-provider if self is skipped.
    Mock::given(method("GET"))
        .and(path("/rpc/v5/search/virtual-dep"))
        .and(query_param("by", "provides"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(multiinfo_json(&[rpc_deps_json(
                "virtual-dep",
                "other-provider",
                &[],
                &[],
                "1.0.0",
            )])),
        )
        .mount(&env.server)
        .await;

    let result = add_pkg_via_rpc(&env, "self-provide-base").await;
    assert!(result.is_ok(), "{result:?}");

    let pkg = Packages::find()
        .filter(packages::Column::Name.eq("self-provide-base"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("package should exist");

    let dep_count = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(pkg.id))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(
        dep_count, 0,
        "self-provided dependencies via provides should be ignored"
    );
}

#[tokio::test]
async fn scenario_k3_self_split_via_provides_with_version_is_ignored() {
    let env = setup_env().await;

    // Provides with version suffix, as in dart=3.13.4 — dependency is unversioned.
    mock_rpc_info(
        &env.server,
        "self-versioned-provide",
        rpc_deps_json(
            "self-versioned-provide",
            "self-versioned-provide",
            &["virtual-dep"],
            &[],
            "1.0.0",
        ),
    )
    .await;
    create_aur_git_repo_with_provides(
        env.aur_root.path(),
        "self-versioned-provide",
        "1.0.0",
        &["virtual-dep"],
        &["virtual-dep=1.0.0"],
    );
    Mock::given(method("GET"))
        .and(path("/rpc/v5/info"))
        .and(query_param("arg[]", "virtual-dep"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(multiinfo_json(&[rpc_deps_json(
                "virtual-dep",
                "other-provider",
                &[],
                &[],
                "1.0.0",
            )])),
        )
        .mount(&env.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rpc/v5/search/virtual-dep"))
        .and(query_param("by", "provides"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(multiinfo_json(&[rpc_deps_json(
                "virtual-dep",
                "other-provider",
                &[],
                &[],
                "1.0.0",
            )])),
        )
        .mount(&env.server)
        .await;

    let result = add_pkg_via_rpc(&env, "self-versioned-provide").await;
    assert!(result.is_ok(), "{result:?}");

    let pkg = Packages::find()
        .filter(packages::Column::Name.eq("self-versioned-provide"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("package should exist");

    let dep_count = Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(pkg.id))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(
        dep_count, 0,
        "versioned self-provides should satisfy unversioned self-dep"
    );
}

#[tokio::test]
async fn scenario_h_queue_missing_buildable_packages_after_migration() {
    let env = setup_env().await;

    let root = packages::ActiveModel {
        name: Set("root".to_string()),
        status: Set(BuildState::Failed),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur {
            name: "root".into(),
        }),
        directly_requested: Set(true),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap()
    .try_into_model()
    .unwrap();

    let mid = packages::ActiveModel {
        name: Set("mid".to_string()),
        status: Set(BuildState::Failed),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur { name: "mid".into() }),
        directly_requested: Set(false),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap()
    .try_into_model()
    .unwrap();

    let leaf = packages::ActiveModel {
        name: Set("leaf".to_string()),
        status: Set(BuildState::Failed),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur {
            name: "leaf".into(),
        }),
        directly_requested: Set(false),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap()
    .try_into_model()
    .unwrap();

    dependencies::ActiveModel {
        dependent_id: Set(root.id),
        dependee_id: Set(mid.id),
        version_constraint: Set(String::new()),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap();

    dependencies::ActiveModel {
        dependent_id: Set(mid.id),
        dependee_id: Set(leaf.id),
        version_constraint: Set(String::new()),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap();

    let queued = enqueue_missing_buildable_packages(
        &env.db,
        &aurcache_activitylog::activity_utils::ActivityLog::discarding(),
    )
    .await
    .unwrap();

    assert_eq!(queued, 1, "only leaf dependency packages should be queued");

    let leaf_builds = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(leaf.id))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(leaf_builds, 1, "leaf dependency should get a build");

    let mid_builds = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(mid.id))
        .all(&env.db)
        .await
        .unwrap();
    assert_eq!(
        mid_builds.len(),
        1,
        "non-leaf dependency should get a WAITING_FOR_DEPS build"
    );
    assert_eq!(
        mid_builds[0].status,
        BuildState::WaitingForDeps,
        "mid should be WAITING_FOR_DEPS while leaf has not built"
    );
}

#[tokio::test]
async fn scenario_i_queue_non_leaf_packages_when_dependencies_are_already_built() {
    let env = setup_env().await;

    let root = packages::ActiveModel {
        name: Set("root".to_string()),
        status: Set(BuildState::Failed),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur {
            name: "root".into(),
        }),
        directly_requested: Set(true),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap()
    .try_into_model()
    .unwrap();

    let mid = packages::ActiveModel {
        name: Set("mid".to_string()),
        status: Set(BuildState::Failed),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur { name: "mid".into() }),
        directly_requested: Set(false),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap()
    .try_into_model()
    .unwrap();

    let leaf = packages::ActiveModel {
        name: Set("leaf".to_string()),
        status: Set(BuildState::Successful),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur {
            name: "leaf".into(),
        }),
        directly_requested: Set(false),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap()
    .try_into_model()
    .unwrap();

    dependencies::ActiveModel {
        dependent_id: Set(root.id),
        dependee_id: Set(mid.id),
        version_constraint: Set(String::new()),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap();

    dependencies::ActiveModel {
        dependent_id: Set(mid.id),
        dependee_id: Set(leaf.id),
        version_constraint: Set(">=1.0".to_string()),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap();

    builds::ActiveModel {
        pkg_id: Set(leaf.id),
        status: Set(BuildState::Successful),
        start_time: Set(Some(1)),
        end_time: Set(Some(2)),
        platform: Set(Platform::X86_64),
        version: Set("1.0.0".to_string()),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap();

    let queued = enqueue_missing_buildable_packages(
        &env.db,
        &aurcache_activitylog::activity_utils::ActivityLog::discarding(),
    )
    .await
    .unwrap();

    assert_eq!(
        queued, 1,
        "startup should queue packages whose dependencies are already built"
    );

    let root_builds = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(root.id))
        .all(&env.db)
        .await
        .unwrap();
    assert_eq!(
        root_builds.len(),
        1,
        "root should have a WAITING_FOR_DEPS build while mid is not yet built"
    );
    assert_eq!(
        root_builds[0].status,
        BuildState::WaitingForDeps,
        "root build should be WAITING_FOR_DEPS"
    );

    let mid_builds = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(mid.id))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(
        mid_builds, 1,
        "non-leaf package should be queued when its deps are satisfied"
    );
}

#[tokio::test]
async fn scenario_j_queue_only_platforms_with_satisfied_dependencies() {
    let env = setup_env().await;

    let root = packages::ActiveModel {
        name: Set("root".to_string()),
        status: Set(BuildState::Failed),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64;aarch64".parse().unwrap()),
        source_data: Set(SourceData::Aur {
            name: "root".into(),
        }),
        directly_requested: Set(true),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap()
    .try_into_model()
    .unwrap();

    let leaf = packages::ActiveModel {
        name: Set("leaf".to_string()),
        status: Set(BuildState::Successful),
        out_of_date: Set(false),
        upstream_version: Set(Some("1.0.0".to_string())),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64;aarch64".parse().unwrap()),
        source_data: Set(SourceData::Aur {
            name: "leaf".into(),
        }),
        directly_requested: Set(false),
        split_packages: Set(None),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap()
    .try_into_model()
    .unwrap();

    dependencies::ActiveModel {
        dependent_id: Set(root.id),
        dependee_id: Set(leaf.id),
        version_constraint: Set(">=1.0".to_string()),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap();

    builds::ActiveModel {
        pkg_id: Set(leaf.id),
        status: Set(BuildState::Successful),
        start_time: Set(Some(1)),
        end_time: Set(Some(2)),
        platform: Set(Platform::X86_64),
        version: Set("1.0.0".to_string()),
        ..Default::default()
    }
    .save(&env.db)
    .await
    .unwrap();

    let queued = enqueue_missing_buildable_packages(
        &env.db,
        &aurcache_activitylog::activity_utils::ActivityLog::discarding(),
    )
    .await
    .unwrap();

    assert_eq!(
        queued, 2,
        "startup should queue the ready dependent platform and any other ready leaf builds"
    );

    let root_x86_builds = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(root.id))
        .filter(builds::Column::Platform.eq(Platform::X86_64))
        .count(&env.db)
        .await
        .unwrap();
    assert_eq!(root_x86_builds, 1, "x86_64 should be queued");

    let root_aarch64_builds = builds::Entity::find()
        .filter(builds::Column::PkgId.eq(root.id))
        .filter(builds::Column::Platform.eq(Platform::Aarch64))
        .all(&env.db)
        .await
        .unwrap();
    assert_eq!(
        root_aarch64_builds.len(),
        1,
        "aarch64 should have a WAITING_FOR_DEPS build until its dependency is built"
    );
    assert_eq!(
        root_aarch64_builds[0].status,
        BuildState::WaitingForDeps,
        "aarch64 root build should be WAITING_FOR_DEPS"
    );
}

/// A failing add must leave the database exactly as it found it.
///
/// Adding a package resolves a whole dependency graph, and resolution does
/// network work that can fail at any point. Packages used to be committed one
/// at a time as they resolved, so a failure part-way through left orphan rows
/// behind — and because dependency resolution prefers an already-tracked
/// package, those orphans went on to satisfy dependencies for *later* adds,
/// silently binding them to a package that would never be built.
///
/// `good-dep` is declared before `broken-dep`, and the planner walks
/// dependencies in declared order, so `good-dep` is fully resolved before the
/// failure occurs.
#[tokio::test]
async fn a_failed_add_commits_nothing() {
    let env = setup_env().await;

    mock_rpc_info(
        &env.server,
        "parent-pkg",
        rpc_deps_json(
            "parent-pkg",
            "parent-pkg",
            &["good-dep", "broken-dep"],
            &[],
            "2.0.0",
        ),
    )
    .await;
    create_aur_git_repo(
        env.aur_root.path(),
        "parent-pkg",
        "2.0.0",
        &["good-dep", "broken-dep"],
    );

    mock_rpc_info(
        &env.server,
        "good-dep",
        rpc_deps_json("good-dep", "good-dep", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "good-dep", "1.0.0", &[]);

    // Resolves as an AUR package, but its sources cannot be fetched — the
    // failure lands after `good-dep` has already been planned.
    mock_rpc_info(
        &env.server,
        "broken-dep",
        rpc_deps_json("broken-dep", "broken-dep", &[], &[], "1.0.0"),
    )
    .await;

    // The batched `info` lookup sends both names in one request and only one
    // mock matches it, so whichever name loses falls through to a provides
    // search. Answer it for both so resolution succeeds either way.
    for name in ["good-dep", "broken-dep"] {
        Mock::given(method("GET"))
            .and(path(format!("/rpc/v5/search/{name}")))
            .and(query_param("by", "provides"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "type": "search",
                "resultcount": 1,
                "results": [rpc_deps_json(name, name, &[], &[], "1.0.0")]
            })))
            .mount(&env.server)
            .await;
    }

    let result = add_pkg_via_rpc(&env, "parent-pkg").await;
    let err = format!("{:?}", result.expect_err("add should fail"));
    // Pin the failure point. Dependency resolution must have *succeeded* — it
    // runs before anything is planned, so failing there would leave nothing
    // behind for trivial reasons and this test would prove nothing. Getting
    // past it means `good-dep` was planned before `broken-dep`'s sources
    // failed, which is the situation that used to leave orphan rows.
    assert!(
        !err.contains("Failed to resolve dependencies"),
        "add failed before planning anything, so this proves nothing: {err}"
    );

    let packages = Packages::find().all(&env.db).await.unwrap();
    assert!(
        packages.is_empty(),
        "a failed add must leave no packages behind, found: {:?}",
        packages.iter().map(|p| &p.name).collect::<Vec<_>>()
    );

    let deps = Dependencies::find().all(&env.db).await.unwrap();
    assert!(
        deps.is_empty(),
        "a failed add must leave no dependency rows"
    );

    let builds = builds::Entity::find().all(&env.db).await.unwrap();
    assert!(builds.is_empty(), "a failed add must enqueue no builds");
}

/// A package from before dependencies were tracked has none recorded; the
/// backfill the upgrade queues records them, adding the dependency itself,
/// and runs once.
#[tokio::test]
async fn a_queued_backfill_records_dependencies() {
    use aurcache_db::helpers::operations;
    use aurcache_utils::package::backfill::{Backfill, backfill_dependencies};

    let env = setup_env().await;
    mock_rpc_info(
        &env.server,
        "parent-pkg",
        rpc_deps_json("parent-pkg", "parent-pkg", &["child-pkg"], &[], "2.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "parent-pkg", "2.0.0", &["child-pkg"]);
    mock_rpc_info(
        &env.server,
        "child-pkg",
        rpc_deps_json("child-pkg", "child-pkg", &[], &[], "1.0.0"),
    )
    .await;
    create_aur_git_repo(env.aur_root.path(), "child-pkg", "1.0.0", &[]);

    let parent = packages::ActiveModel {
        name: Set("parent-pkg".to_string()),
        status: Set(BuildState::Successful),
        out_of_date: Set(false),
        build_flags: Set(Default::default()),
        platforms: Set("x86_64".parse().unwrap()),
        source_data: Set(SourceData::Aur {
            name: "parent-pkg".to_string(),
        }),
        directly_requested: Set(true),
        ..Default::default()
    }
    .insert(&env.db)
    .await
    .unwrap();
    let queued = operations::create(&env.db, operations::KIND_DEPENDENCY_BACKFILL, 1)
        .await
        .unwrap();

    let services = services(&env);
    assert_eq!(
        backfill_dependencies(&services).await.unwrap(),
        Backfill::Ran
    );

    let child = Packages::find()
        .filter(packages::Column::Name.eq("child-pkg"))
        .one(&env.db)
        .await
        .unwrap()
        .expect("the dependency is added");
    assert!(!child.directly_requested);
    Dependencies::find()
        .filter(dependencies::Column::DependentId.eq(parent.id))
        .filter(dependencies::Column::DependeeId.eq(child.id))
        .one(&env.db)
        .await
        .unwrap()
        .expect("the edge is recorded");
    let operation = operations::get(&env.db, queued).await.unwrap().unwrap();
    assert!(operation.finished_at.is_some(), "the operation is closed");
    assert_eq!(operation.completed, 1);

    assert_eq!(
        backfill_dependencies(&services).await.unwrap(),
        Backfill::NotQueued
    );
}
