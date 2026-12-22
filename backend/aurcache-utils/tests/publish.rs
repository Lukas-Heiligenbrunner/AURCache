//! Publishing a build a worker has handed over: what reaches the repository,
//! what the database records, and what a failure leaves untouched.

use aurcache_activitylog::activity_utils::ActivityLog;
use aurcache_common::build_state::{BuildState, BuildTrigger};
use aurcache_db::prelude::{Builds, Files, Packages};
use aurcache_utils::publish::{interrupted, publish_build, publish_with_recovery};
use aurcache_utils::repository::Repository;
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait};
use std::path::PathBuf;

mod common;
use common::{listed, pkg, pkg_zst, quiet_logs};

fn filename(pkgname: &str, pkgver: &str) -> String {
    pkg(pkgname, pkgver, "x86_64").filename()
}

async fn db() -> DatabaseConnection {
    quiet_logs();
    aurcache_db::testing::memory_db().await
}

async fn package(db: &DatabaseConnection, id: i32, name: &str) {
    db.execute_unprepared(&format!(
        "INSERT INTO packages \
         (id, name, status, out_of_date, build_flags, platforms, source_data, directly_requested) \
         VALUES ({id}, '{name}', {}, 1, '', 'x86_64', '{{\"type\":\"aur\",\"name\":\"{name}\"}}', 1)",
        BuildState::Publishing.as_i32()
    ))
    .await
    .unwrap();
}

/// Build `id` of package `pkg_id`, handed over by worker 7 and being published.
async fn publishing_build(db: &DatabaseConnection, id: i32, pkg_id: i32) {
    db.execute_unprepared(&format!(
        "INSERT INTO builds (id, pkg_id, status, start_time, platform, version, number, worker_id) \
         VALUES ({id}, {pkg_id}, {}, 1, 'x86_64', '', {id}, 7)",
        BuildState::Publishing.as_i32()
    ))
    .await
    .unwrap();
}

fn stage(repo: &Repository, build_id: i32, pkgname: &str, pkgver: &str) -> PathBuf {
    let dir = repo.staging_dir(build_id);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(filename(pkgname, pkgver));
    std::fs::write(&path, pkg(pkgname, pkgver, "x86_64").bytes()).unwrap();
    path
}

async fn status(db: &DatabaseConnection, build_id: i32) -> BuildState {
    Builds::find_by_id(build_id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
        .status
}

async fn log_of(pkgbase: &str, number: i32) -> String {
    std::fs::read_to_string(aurcache_common::fs::build_log_path(pkgbase, number))
        .unwrap_or_default()
}

#[tokio::test]
async fn a_database_error_preserves_staging_for_recovery() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    let staged = stage(&repo, 1, "hello", "1.0-1");
    let original = std::fs::read(&staged).unwrap();
    db.clone().close().await.unwrap();

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(std::fs::read(&staged).unwrap(), original);
    assert!(listed(tmp.path(), "x86_64").is_empty());
}

#[tokio::test]
async fn a_published_build_is_in_the_repository_and_recorded() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    let staged = stage(&repo, 1, "hello", "2.12.1-1");
    let size = std::fs::metadata(&staged).unwrap().len();

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Successful);
    let build = Builds::find_by_id(1).one(&db).await.unwrap().unwrap();
    // The version comes from the package file, the server's authority on what
    // was actually built.
    assert_eq!(build.version, "2.12.1-1");
    assert_eq!(build.size, Some(i64::try_from(size).unwrap()));
    assert!(build.end_time.is_some());
    assert_eq!(build.worker_id, Some(7), "still names who built it");

    let pkg = Packages::find_by_id(1).one(&db).await.unwrap().unwrap();
    assert_eq!(pkg.status, BuildState::Successful);
    assert!(!pkg.out_of_date);
    assert_eq!(pkg.upstream_version.as_deref(), Some("2.12.1-1"));

    let rows = Files::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].filename, filename("hello", "2.12.1-1"));
    assert_eq!(rows[0].size, Some(i64::try_from(size).unwrap()));

    assert_eq!(listed(tmp.path(), "x86_64"), ["hello-2.12.1-1"]);
    assert!(
        tmp.path()
            .join("x86_64")
            .join(filename("hello", "2.12.1-1"))
            .exists()
    );
    assert!(!repo.staging_dir(1).exists(), "staging is cleared");
}

/// A server that signs publishes each package with its detached signature,
/// the same signature in its entry, and the database signed beside it.
#[tokio::test]
async fn a_signing_server_publishes_the_package_signed() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path())
        .with_key(aurcache_signing::InstanceKey::generate(None).unwrap());
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    stage(&repo, 1, "hello", "2.12.1-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Successful);
    let key = repo.key().unwrap();
    let dir = tmp.path().join("x86_64");
    let package = dir.join(filename("hello", "2.12.1-1"));
    let signature = std::fs::read(dir.join(format!("{}.sig", filename("hello", "2.12.1-1"))))
        .expect("the package is published with its signature");
    assert!(key.verifies(&signature, &std::fs::read(&package).unwrap()));
    let entries = pacman_repo_utils::listed_packages(&dir.join("repo.db.tar.gz")).unwrap();
    assert_eq!(entries[0].signature.as_ref(), Some(&signature));
    let db_signature = std::fs::read(dir.join("repo.db.tar.gz.sig")).unwrap();
    assert!(key.verifies(
        &db_signature,
        &std::fs::read(dir.join("repo.db.tar.gz")).unwrap()
    ));
}

/// A package published signed, then rebuilt under the same file name once the
/// server no longer signs, is published unsigned: the old signature, over
/// the file the rebuild replaced, goes with it, rather than stay for pacman
/// to check the new file against and refuse.
#[tokio::test]
async fn a_rebuild_once_signing_is_off_takes_the_old_signature_away() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let signing = Repository::new(tmp.path())
        .with_key(aurcache_signing::InstanceKey::generate(None).unwrap());
    signing.init().unwrap();
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    stage(&signing, 1, "hello", "2.12.1-1");
    publish_build(&db, &signing, &ActivityLog::discarding(), 1).await;
    let dir = tmp.path().join("x86_64");
    let name = filename("hello", "2.12.1-1");
    let signature = dir.join(format!("{name}.sig"));
    assert!(signature.exists(), "published signed");

    let unsigned = Repository::new(tmp.path());
    unsigned.init().unwrap();
    publishing_build(&db, 2, 1).await;
    let staged = stage(&unsigned, 2, "hello", "2.12.1-1");
    // The same version built again: the same name, other bytes.
    let rebuilt = pkg_zst("pkgname = hello\npkgver = 2.12.1-1\narch = x86_64\npkgdesc = rebuilt\n");
    std::fs::write(&staged, &rebuilt).unwrap();
    publish_build(&db, &unsigned, &ActivityLog::discarding(), 2).await;

    assert_eq!(status(&db, 2).await, BuildState::Successful);
    assert_eq!(std::fs::read(dir.join(&name)).unwrap(), rebuilt);
    assert!(!signature.exists(), "the old signature went with its file");
    let entries = pacman_repo_utils::listed_packages(&dir.join("repo.db.tar.gz")).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].signature, None);
    assert!(!dir.join("repo.db.tar.gz.sig").exists());
    assert!(!dir.join("repo.db.sig").exists());
}

/// A new version replaces the old one in the database and the `files` rows at
/// once; the old file stays downloadable until the sweep, for clients that
/// synced before.
#[tokio::test]
async fn a_new_version_replaces_the_old_one() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    stage(&repo, 1, "hello", "1.0-1");
    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    publishing_build(&db, 2, 1).await;
    stage(&repo, 2, "hello", "1.1-1");
    publish_build(&db, &repo, &ActivityLog::discarding(), 2).await;

    assert_eq!(status(&db, 2).await, BuildState::Successful);
    assert_eq!(listed(tmp.path(), "x86_64"), ["hello-1.1-1"]);
    let rows = Files::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].filename, filename("hello", "1.1-1"));

    let old = tmp.path().join("x86_64").join(filename("hello", "1.0-1"));
    assert!(old.exists(), "retired, not yet swept");
    repo.sweep(&db, std::time::Duration::ZERO).await.unwrap();
    assert!(!old.exists());
    assert!(
        tmp.path()
            .join("x86_64")
            .join(filename("hello", "1.1-1"))
            .exists()
    );
}

/// `other` published `hello` before, and `hello` builds it now.
async fn hello_published_by_other(db: &DatabaseConnection, version: &str) {
    package(db, 1, "other").await;
    package(db, 2, "hello").await;
    db.execute_unprepared(&format!(
        "INSERT INTO files (filename, platform, package_id) VALUES ('{}', 'x86_64', 1)",
        filename("hello", version)
    ))
    .await
    .unwrap();
    publishing_build(db, 1, 2).await;
}

/// Another package's entry of a name is stale once its package no longer
/// builds the name, and leaves `repo.db` whatever its version.
#[tokio::test]
async fn another_packages_stale_entry_of_the_name_is_retired() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    hello_published_by_other(&db, "1.0-1").await;
    stage(&repo, 1, "hello", "2.12.1-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Successful);
    let rows = Files::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].package_id, 2);
    assert_eq!(listed(tmp.path(), "x86_64"), ["hello-2.12.1-1"]);
}

/// A name that another package is still expected to build is refused, and
/// the refusal leaves the repository exactly as it was.
#[tokio::test]
async fn a_name_another_package_builds_fails_the_build_and_changes_nothing() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    hello_published_by_other(&db, "2.12.1-1").await;
    db.execute_unprepared(
        "UPDATE packages SET split_packages = '[\"other\",\"hello\"]' WHERE id = 1",
    )
    .await
    .unwrap();
    stage(&repo, 1, "hello", "2.12.1-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Failed);
    let log = log_of("hello", 1).await;
    assert!(
        log.contains("'hello' is already built by package 'other'"),
        "{log}"
    );
    assert!(log.contains("`aurcli pkg update --force hello`"), "{log}");
    assert_eq!(
        aurcache_utils::publish::shared_names(&db).await.unwrap(),
        [aurcache_utils::publish::SharedName {
            name: "hello".to_string(),
            packages: vec!["hello".to_string(), "other".to_string()],
        }],
        "the startup warning names it"
    );
    let pkg = Packages::find_by_id(2).one(&db).await.unwrap().unwrap();
    assert_eq!(pkg.status, BuildState::Failed);
    let rows = Files::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].package_id, 1, "the other package keeps its file");
    assert!(
        listed(tmp.path(), "x86_64").is_empty(),
        "nothing reached repo.db"
    );
    assert!(
        !tmp.path()
            .join("x86_64")
            .join(filename("hello", "2.12.1-1"))
            .exists()
    );
    assert!(
        !repo.staging_dir(1).exists(),
        "staging is cleared on failure too"
    );
}

/// A refused upload is fixed by uploading again: updating the package would
/// build it rather than publish the files.
#[tokio::test]
async fn a_refused_upload_says_to_upload_again() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "holder").await;
    package(&db, 2, "uploaded").await;
    db.execute_unprepared(
        "UPDATE packages SET split_packages = '[\"holder\",\"uploaded\"]' WHERE id = 1",
    )
    .await
    .unwrap();
    publishing_build(&db, 1, 2).await;
    db.execute_unprepared(&format!(
        "UPDATE builds SET trigger = {} WHERE id = 1",
        BuildTrigger::Upload.as_i32()
    ))
    .await
    .unwrap();
    stage(&repo, 1, "uploaded", "1.0-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Failed);
    let log = log_of("uploaded", 1).await;
    assert!(
        log.contains("upload the files again with `aurcli pkg upload uploaded <files>...`"),
        "{log}"
    );
}

/// A `files` row left behind by a package that no longer exists must not block
/// the artifact being published again: it is a leftover, not a claim.
///
/// `files.package_id` is a foreign key, so the constraint has to be off to
/// write such a row at all -- which is exactly the database this covers.
#[tokio::test]
async fn a_file_whose_owner_is_gone_is_claimed() {
    let db = db().await;
    db.execute_unprepared("PRAGMA foreign_keys = OFF;")
        .await
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 2, "hello").await;
    db.execute_unprepared(&format!(
        "INSERT INTO files (filename, platform, package_id) VALUES ('{}', 'x86_64', 1)",
        filename("hello", "2.12.1-1")
    ))
    .await
    .unwrap();
    publishing_build(&db, 1, 2).await;
    stage(&repo, 1, "hello", "2.12.1-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Successful);
    let rows = Files::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1, "claimed, not duplicated");
    assert_eq!(rows[0].package_id, 2);
}

/// Artifacts named for another package are never published.
#[tokio::test]
async fn a_wrong_named_artifact_fails_the_build() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    stage(&repo, 1, "openssh", "9.9-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Failed);
    assert!(Files::find().all(&db).await.unwrap().is_empty());
    assert!(listed(tmp.path(), "x86_64").is_empty());
}

/// A file named for this package but holding another, another version or
/// another arch, is refused too: the `repo.db` entry would be made from what
/// it holds, in the `repo.db` its name picks.
#[tokio::test]
async fn an_artifact_holding_another_package_fails_the_build() {
    for [pkgname, pkgver, arch] in [
        ["openssh", "1.0-1", "x86_64"],
        ["hello", "2.0-1", "x86_64"],
        ["hello", "1.0-1", "aarch64"],
    ] {
        let db = db().await;
        let tmp = tempfile::tempdir().unwrap();
        let repo = Repository::new(tmp.path());
        package(&db, 1, "hello").await;
        publishing_build(&db, 1, 1).await;
        let dir = repo.staging_dir(1);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(filename("hello", "1.0-1")),
            pkg(pkgname, pkgver, arch).bytes(),
        )
        .unwrap();

        publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

        assert_eq!(
            status(&db, 1).await,
            BuildState::Failed,
            "{pkgname} {pkgver} {arch}"
        );
        assert!(Files::find().all(&db).await.unwrap().is_empty());
        assert!(listed(tmp.path(), "x86_64").is_empty());
    }
}

/// A restart mid-publish leaves the build `PUBLISHING` with its upload staged;
/// publishing it again from there completes it.
#[tokio::test]
async fn an_interrupted_publication_is_resumed_from_staging() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    stage(&repo, 1, "hello", "1.0-1");

    assert_eq!(interrupted(&db, &repo).await.unwrap(), [1]);
    for build_id in interrupted(&db, &repo).await.unwrap() {
        publish_build(&db, &repo, &ActivityLog::discarding(), build_id).await;
    }

    assert_eq!(status(&db, 1).await, BuildState::Successful);
    assert!(interrupted(&db, &repo).await.unwrap().is_empty());
    assert_eq!(listed(tmp.path(), "x86_64"), ["hello-1.0-1"]);
}

/// A build no longer being published -- already done, or cancelled meanwhile --
/// is left alone.
#[tokio::test]
async fn a_build_not_publishing_is_left_alone() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    db.execute_unprepared(&format!(
        "UPDATE builds SET status = {} WHERE id = 1",
        BuildState::Failed.as_i32()
    ))
    .await
    .unwrap();
    let staged = stage(&repo, 1, "hello", "1.0-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Failed);
    assert!(staged.exists());
    assert!(listed(tmp.path(), "x86_64").is_empty());
}

#[tokio::test]
async fn failed_dependent_promotion_preserves_staging_until_retry() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "hello").await;
    package(&db, 2, "dependent").await;
    publishing_build(&db, 1, 1).await;
    publishing_build(&db, 2, 2).await;
    db.execute_unprepared(&format!(
        "UPDATE builds SET status = {} WHERE id = 2",
        BuildState::WaitingForDeps.as_i32()
    ))
    .await
    .unwrap();
    db.execute_unprepared("INSERT INTO dependencies (dependent_id, dependee_id, version_constraint) VALUES (2, 1, '')").await.unwrap();
    db.execute_unprepared("CREATE TRIGGER reject_promotion BEFORE UPDATE OF status ON builds WHEN OLD.id = 2 BEGIN SELECT RAISE(ABORT, 'promotion failed'); END").await.unwrap();
    stage(&repo, 1, "hello", "1.0-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;
    assert_eq!(status(&db, 1).await, BuildState::Successful);
    assert_eq!(status(&db, 2).await, BuildState::WaitingForDeps);
    assert!(repo.staging_dir(1).is_dir());
    assert_eq!(interrupted(&db, &repo).await.unwrap(), [1]);

    db.execute_unprepared("DROP TRIGGER reject_promotion")
        .await
        .unwrap();
    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;
    assert_eq!(status(&db, 2).await, BuildState::Enqueued);
    assert!(!repo.staging_dir(1).exists());
}

#[tokio::test]
async fn recovery_promotes_dependents_when_success_was_already_recorded() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "hello").await;
    publishing_build(&db, 1, 1).await;
    stage(&repo, 1, "hello", "1.0-1");
    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;
    package(&db, 2, "dependent").await;
    publishing_build(&db, 2, 2).await;
    db.execute_unprepared(&format!(
        "UPDATE builds SET status = {} WHERE id = 2",
        BuildState::WaitingForDeps.as_i32()
    ))
    .await
    .unwrap();
    db.execute_unprepared("INSERT INTO dependencies (dependent_id, dependee_id, version_constraint) VALUES (2, 1, '')").await.unwrap();
    // This is the durable state after recording success but before notifying
    // dependents and removing the upload directory.
    stage(&repo, 1, "hello", "1.0-1");
    assert_eq!(interrupted(&db, &repo).await.unwrap(), [1]);
    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;
    assert_eq!(status(&db, 2).await, BuildState::Enqueued);
    assert!(!repo.staging_dir(1).exists());
    assert!(interrupted(&db, &repo).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_background_publication_finishes_after_the_sweep_recovers_its_files() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = std::sync::Arc::new(Repository::new(tmp.path()));
    package(&db, 1, "hello").await;
    package(&db, 2, "dependent").await;
    publishing_build(&db, 1, 1).await;
    publishing_build(&db, 2, 2).await;
    db.execute_unprepared(&format!(
        "UPDATE builds SET status = {} WHERE id = 2",
        BuildState::WaitingForDeps.as_i32()
    ))
    .await
    .unwrap();
    db.execute_unprepared("INSERT INTO dependencies (dependent_id, dependee_id, version_constraint) VALUES (2, 1, '')").await.unwrap();
    stage(&repo, 1, "hello", "1.0-1");
    let blocked = tmp.path().join("x86_64").join(filename("hello", "1.0-1"));
    std::fs::create_dir_all(&blocked).unwrap();

    let mut publishing = {
        let (db, repo) = (db.clone(), std::sync::Arc::clone(&repo));
        tokio::spawn(async move {
            publish_with_recovery(&db, &repo, &ActivityLog::discarding(), 1).await;
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if db
                .query_one_raw(sea_orm::Statement::from_string(
                    db.get_database_backend(),
                    "SELECT id FROM repository_updates",
                ))
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // The task remains alive after the failed rename, awaiting its retry.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut publishing)
            .await
            .is_err()
    );
    assert_eq!(status(&db, 1).await, BuildState::Publishing);
    assert!(
        db.query_one_raw(sea_orm::Statement::from_string(
            db.get_database_backend(),
            "SELECT id FROM repository_updates"
        ))
        .await
        .unwrap()
        .is_some()
    );
    std::fs::remove_dir(&blocked).unwrap();
    repo.sweep(&db, std::time::Duration::from_secs(3600))
        .await
        .unwrap();
    assert!(blocked.is_file());
    assert!(!listed(tmp.path(), "x86_64").is_empty());

    tokio::time::timeout(std::time::Duration::from_secs(10), publishing)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status(&db, 1).await, BuildState::Successful);
    assert_eq!(status(&db, 2).await, BuildState::Enqueued);
    assert!(!repo.staging_dir(1).exists());
}

#[tokio::test]
async fn a_background_publication_retries_failed_dependent_promotion() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = std::sync::Arc::new(Repository::new(tmp.path()));
    package(&db, 1, "hello").await;
    package(&db, 2, "dependent").await;
    publishing_build(&db, 1, 1).await;
    publishing_build(&db, 2, 2).await;
    db.execute_unprepared(&format!(
        "UPDATE builds SET status = {} WHERE id = 2",
        BuildState::WaitingForDeps.as_i32()
    ))
    .await
    .unwrap();
    db.execute_unprepared("INSERT INTO dependencies (dependent_id, dependee_id, version_constraint) VALUES (2, 1, '')").await.unwrap();
    db.execute_unprepared("CREATE TRIGGER reject_promotion BEFORE UPDATE OF status ON builds WHEN OLD.id = 2 BEGIN SELECT RAISE(ABORT, 'promotion failed'); END").await.unwrap();
    stage(&repo, 1, "hello", "1.0-1");

    let mut publishing = {
        let (db, repo) = (db.clone(), std::sync::Arc::clone(&repo));
        tokio::spawn(async move {
            publish_with_recovery(&db, &repo, &ActivityLog::discarding(), 1).await;
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while status(&db, 1).await != BuildState::Successful {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut publishing)
            .await
            .is_err()
    );
    assert_eq!(status(&db, 1).await, BuildState::Successful);
    assert_eq!(status(&db, 2).await, BuildState::WaitingForDeps);
    assert!(repo.staging_dir(1).is_dir());

    db.execute_unprepared("DROP TRIGGER reject_promotion")
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), publishing)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status(&db, 2).await, BuildState::Enqueued);
    assert!(!repo.staging_dir(1).exists());
}

/// One build may not stage two files of one package name, whichever
/// versions they are: `repo.db` would list both.
#[tokio::test]
async fn a_build_staging_a_name_twice_fails() {
    let db = db().await;
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::new(tmp.path());
    package(&db, 1, "twice").await;
    publishing_build(&db, 1, 1).await;
    stage(&repo, 1, "twice", "1.0-1");
    stage(&repo, 1, "twice", "2.0-1");

    publish_build(&db, &repo, &ActivityLog::discarding(), 1).await;

    assert_eq!(status(&db, 1).await, BuildState::Failed);
    let log = log_of("twice", 1).await;
    assert!(log.contains("two files of one package name"), "{log}");
    assert!(Files::find().all(&db).await.unwrap().is_empty());
    assert!(
        listed(tmp.path(), "x86_64").is_empty(),
        "nothing reached repo.db"
    );
}
