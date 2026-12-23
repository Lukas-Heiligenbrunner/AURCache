//! Reading and writing settings.
//!
//! A value resolves `Package -> Env -> Global -> Default`: a value set for the
//! package, then the setting's environment variable, then the value set for the
//! server, then the built-in default. [`key`] names each setting with the type
//! it is read as, so a setting is read as the same type everywhere.

mod parser;

pub use parser::{ByteSize, ParseSetting, Seconds, SshKeyName};

use aurcache_common::env_warning::{self, Reader};
use aurcache_common::server_env::Var;
use aurcache_common::settings::{
    ApplicationSettings, Scope, Setting, SettingSource, SettingsEntry, SettingsMeta,
};
use aurcache_db::{packages, settings};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, FromQueryResult, JoinType,
    QueryFilter, QuerySelect, RelationTrait,
};
use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;

/// A setting, and the type its value is read as.
pub struct Key<T> {
    setting: Setting,
    value: PhantomData<fn() -> T>,
}

impl<T> Key<T> {
    const fn of(setting: Setting) -> Self {
        Self {
            setting,
            value: PhantomData,
        }
    }
}

impl<T> Clone for Key<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Key<T> {}

/// Every setting, typed. The one place a setting's type is stated.
pub mod key {
    use super::{ByteSize, Key, Seconds, Setting, SshKeyName};
    use aurcache_common::settings::LocalNetworkMode;

    pub const VERSION_CHECK_INTERVAL: Key<Seconds> = Key::of(Setting::VersionCheckInterval);
    /// A crontab schedule; empty is off.
    pub const AUTO_UPDATE_SCHEDULE: Key<Option<String>> = Key::of(Setting::AutoUpdateSchedule);
    pub const BUILD_ON_NEW_VERSION: Key<bool> = Key::of(Setting::BuildOnNewVersion);
    pub const PERSISTENT_BUILDDIR: Key<bool> = Key::of(Setting::PersistentBuilddir);
    pub const DATE_FORMAT: Key<String> = Key::of(Setting::DateFormat);
    pub const JOB_TIMEOUT: Key<Seconds> = Key::of(Setting::JobTimeout);
    pub const MAX_ARTIFACT_SIZE: Key<ByteSize> = Key::of(Setting::MaxArtifactSize);
    pub const MAKEPKG_CONF: Key<String> = Key::of(Setting::MakepkgConf);
    pub const PACMAN_CONF: Key<String> = Key::of(Setting::PacmanConf);
    pub const PARSE_NETWORK: Key<bool> = Key::of(Setting::ParseNetwork);
    /// The name of a worker-held SSH key. A value that is no name reads as
    /// the default, `default`, with a warning.
    pub const BUILD_SSH_KEY: Key<SshKeyName> = Key::of(Setting::BuildSshKey);
    /// Whether a package's builds may reach the local network; `auto`
    /// follows where its source is ([`crate::source_host`]).
    pub const BUILD_LOCAL_NETWORK: Key<LocalNetworkMode> = Key::of(Setting::BuildLocalNetwork);
}

/// One setting's value for `pkg_id` (`None` for the whole server), and where it
/// came from.
///
/// A value that does not parse as the key's type falls back to the default,
/// with a warning: a stored value is already there, and a setting nobody can
/// read is worse than one at its default.
pub async fn get<T: ParseSetting>(
    db: &DatabaseConnection,
    key: Key<T>,
    pkg_id: Option<i32>,
) -> Result<SettingsEntry<T>, sea_orm::DbErr> {
    // The environment outranks everything stored but a package's own value,
    // so when no package value can apply and the environment has one there is
    // nothing to read: the answer does not wait on, or fail with, the database.
    let stored = if env_decides(key.setting, pkg_id) {
        Stored::nothing(pkg_id)
    } else {
        Stored::one(db, key.setting, pkg_id).await?
    };
    Ok(resolve(&stored, key))
}

/// Whether the environment answers for `setting` whatever is stored.
fn env_decides(setting: Setting, pkg_id: Option<i32>) -> bool {
    let meta = setting.meta();
    let package_may_override = pkg_id.is_some() && meta.scope == Scope::Package;
    !package_may_override && env_value(setting).is_some()
}

/// `setting`'s value in the environment, if it has one there; an empty one is
/// none for a setting whose empty value inherits ([`Setting::empty_inherits`]).
fn env_value(setting: Setting) -> Option<String> {
    let value = std::env::var(setting.meta().env_name?).ok()?;
    (!(value.is_empty() && setting.empty_inherits())).then_some(value)
}

/// The values stored for the server and for one package, as one read saw
/// them.
struct Stored {
    pkg_id: Option<i32>,
    /// The package's name, read with its values: `None` when it has none.
    pkgbase: Option<String>,
    package: HashMap<String, String>,
    global: HashMap<String, String>,
}

/// A stored value, and the name of the package that it is for.
#[derive(FromQueryResult)]
struct StoredRow {
    key: String,
    value: Option<String>,
    pkg_id: i32,
    /// `None` for a server-wide value.
    pkgbase: Option<String>,
}

impl Stored {
    /// What is stored for `setting`, for the server and for `pkg_id`.
    async fn one(
        db: &DatabaseConnection,
        setting: Setting,
        pkg_id: Option<i32>,
    ) -> Result<Self, sea_orm::DbErr> {
        Self::load(db, Some(setting), pkg_id).await
    }

    /// What is stored for every setting, for the server and for `pkg_id`.
    async fn every(db: &DatabaseConnection, pkg_id: Option<i32>) -> Result<Self, sea_orm::DbErr> {
        Self::load(db, None, pkg_id).await
    }

    /// Nothing stored, as when the database need not be asked.
    fn nothing(pkg_id: Option<i32>) -> Self {
        Self {
            pkg_id,
            pkgbase: None,
            package: HashMap::new(),
            global: HashMap::new(),
        }
    }

    /// A failed read must reach the caller: a missing row permits fallback, a
    /// broken database does not.
    async fn load(
        db: &DatabaseConnection,
        setting: Option<Setting>,
        pkg_id: Option<i32>,
    ) -> Result<Self, sea_orm::DbErr> {
        let scopes = std::iter::once(settings::scope(None))
            .chain(pkg_id.map(|id| settings::scope(Some(id))));
        // The package's name comes with its rows, for the warning about a
        // value that does not parse.
        let mut query = settings::Entity::find()
            .select_only()
            .columns([
                settings::Column::Key,
                settings::Column::Value,
                settings::Column::PkgId,
            ])
            .column_as(packages::Column::Name, "pkgbase")
            .join(JoinType::LeftJoin, settings::Relation::Package.def())
            .filter(settings::Column::PkgId.is_in(scopes));
        if let Some(setting) = setting {
            query = query.filter(settings::Column::Key.eq(setting.meta().key));
        }
        let mut stored = Self::nothing(pkg_id);
        for row in query.into_model::<StoredRow>().all(db).await? {
            let Some(value) = row.value else { continue };
            match settings::package_of(row.pkg_id) {
                Some(_) => {
                    stored.pkgbase = row.pkgbase;
                    stored.package.insert(row.key, value)
                }
                None => stored.global.insert(row.key, value),
            };
        }
        Ok(stored)
    }
}

/// `key`'s value for the package `stored` was read for, from what is stored
/// and the environment: `Package -> Env -> Global -> Default`.
fn resolve<T: ParseSetting>(stored: &Stored, key: Key<T>) -> SettingsEntry<T> {
    resolve_with_env(stored, key, env_value(key.setting))
}

/// [`resolve`], with `env` as the environment's value for `key`.
fn resolve_with_env<T: ParseSetting>(
    stored: &Stored,
    key: Key<T>,
    env: Option<String>,
) -> SettingsEntry<T> {
    let setting = key.setting.meta();

    let parse_or_default = |value: &str, origin: Origin<'_>| -> T {
        T::parse_setting(value).unwrap_or_else(|expected| {
            let warning = Unparsed {
                setting: key.setting,
                origin,
                value,
                expected: &expected,
            };
            tracing::warn!("{warning}");
            parse_default(&setting)
        })
    };

    // 1. The value set for the package: explicit intent for one package wins
    //    over the deployment-wide environment. Only for a setting a package
    //    can override; anything else has one value for the whole server.
    if let Some(pid) = stored.pkg_id
        && setting.scope == Scope::Package
        && let Some(v) = stored.package.get(setting.key)
    {
        let origin = match &stored.pkgbase {
            Some(pkgbase) => Origin::Package { pkgbase },
            // Only a package that is gone has no name.
            None => Origin::DeletedPackage { pkg_id: pid },
        };
        return SettingsEntry {
            value: parse_or_default(v, origin),
            source: SettingSource::Package,
        };
    }

    // 2. The environment: the deployment's override of the server-wide value.
    if let Some(env_name) = setting.env_name
        && let Some(env_value) = env
    {
        return SettingsEntry {
            value: parse_or_default(&env_value, Origin::Env(Var(env_name))),
            source: SettingSource::Env,
        };
    }

    // 3. The value set for the server.
    if let Some(v) = stored.global.get(setting.key) {
        return SettingsEntry {
            value: parse_or_default(v, Origin::Server),
            source: SettingSource::Global,
        };
    }

    // 4. The built-in default.
    SettingsEntry {
        value: parse_default(&setting),
        source: SettingSource::Default,
    }
}

/// Where a value that does not parse came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin<'a> {
    /// The value set for the package named `pkgbase`.
    Package { pkgbase: &'a str },
    /// The value left by the package `pkg_id`, which no longer exists.
    DeletedPackage { pkg_id: i32 },
    /// The setting's environment variable.
    Env(Var),
    /// The value set for the server.
    Server,
}

/// A value of `setting` that does not parse, so the server uses the setting's
/// built-in default instead. Shown, it says how to fix it where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unparsed<'a> {
    setting: Setting,
    origin: Origin<'a>,
    value: &'a str,
    /// What would parse, from [`ParseSetting::parse_setting`].
    expected: &'a str,
}

impl fmt::Display for Unparsed<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            setting,
            origin,
            value,
            expected,
        } = *self;
        let SettingsMeta { key, default, .. } = setting.meta();
        let consequence = format!("{expected}. The server uses the built-in default, {default}.");
        match origin {
            Origin::Env(var) => write!(
                f,
                "{}",
                env_warning::Unparsed {
                    reader: Reader::Server,
                    var: var.name(),
                    value,
                    expected,
                    default,
                }
            ),
            Origin::Package { pkgbase } => write!(
                f,
                "The {key} of package {pkgbase} is {value:?}: {consequence} Change or reset it \
                 in the Build config of {pkgbase}."
            ),
            Origin::DeletedPackage { pkg_id } => write!(
                f,
                "The {key} stored for the deleted package #{pkg_id} is {value:?}: {consequence} \
                 The value is harmless, because nothing builds that package any more."
            ),
            Origin::Server => {
                write!(f, "The server's {key} is {value:?}: {consequence} ")?;
                match setting.page() {
                    Some(page) => write!(f, "Change or reset it on the {} page.", page.title()),
                    None => write!(f, "Reset it with `aurcli raw DELETE /settings/{key}`."),
                }
            }
        }
    }
}

/// One setting's value as written, whatever its type: for showing and editing
/// it as text.
pub async fn raw(
    db: &DatabaseConnection,
    setting: Setting,
    pkg_id: Option<i32>,
) -> Result<SettingsEntry<String>, sea_orm::DbErr> {
    get(db, Key::of(setting), pkg_id).await
}

/// Parse a setting's built-in default. The defaults are compile-time constants
/// chosen to match each setting's type, so a failure here is a programming bug.
fn parse_default<T: ParseSetting>(setting: &SettingsMeta) -> T {
    T::parse_setting(setting.default).unwrap_or_else(|e| {
        panic!(
            "built-in default '{}' for setting {} is not parseable: {e}",
            setting.default, setting.key
        )
    })
}

/// Every setting for `pkg_id`, resolved from one read of what is stored.
pub async fn all(
    db: &DatabaseConnection,
    pkg_id: Option<i32>,
) -> Result<ApplicationSettings, sea_orm::DbErr> {
    let stored = Stored::every(db, pkg_id).await?;
    // Seconds on the wire, as they always were; written as durations.
    let seconds = |entry: SettingsEntry<Seconds>| SettingsEntry {
        value: u32::try_from(entry.value.0).unwrap_or(u32::MAX),
        source: entry.source,
    };
    Ok(ApplicationSettings {
        version_check_interval: seconds(resolve(&stored, key::VERSION_CHECK_INTERVAL)),
        auto_update_schedule: resolve(&stored, key::AUTO_UPDATE_SCHEDULE),
        job_timeout: seconds(resolve(&stored, key::JOB_TIMEOUT)),
        max_artifact_size: {
            let entry = resolve(&stored, key::MAX_ARTIFACT_SIZE);
            SettingsEntry {
                value: entry.value.0,
                source: entry.source,
            }
        },
        date_format: resolve(&stored, key::DATE_FORMAT),
        build_on_new_version: resolve(&stored, key::BUILD_ON_NEW_VERSION),
        persistent_builddir: resolve(&stored, key::PERSISTENT_BUILDDIR),
        parse_network: resolve(&stored, key::PARSE_NETWORK),
        build_ssh_key: {
            let entry = resolve(&stored, key::BUILD_SSH_KEY);
            SettingsEntry {
                value: entry.value.0,
                source: entry.source,
            }
        },
        build_local_network: resolve(&stored, key::BUILD_LOCAL_NETWORK),
    })
}

/// A value to store for a setting, or `None` to remove the one stored.
pub struct Change {
    pub setting: Setting,
    /// The package it is for; `None` for the whole server.
    pub pkg_id: Option<i32>,
    pub value: Option<String>,
}

/// What [`write`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Write {
    /// Every change is stored.
    Written,
    /// A value was given for a package, for a setting that applies to the whole
    /// server; nothing was stored.
    GlobalOnly(Setting),
}

/// Store and remove values: removals first, then every new value in one
/// upsert.
///
/// All or nothing: a package value for a server-wide setting refuses the
/// whole set, since nothing would ever read it. Removing one stays allowed --
/// it is how a stray row goes. An empty value for a setting whose empty value
/// inherits ([`Setting::empty_inherits`]) removes the one stored.
pub async fn write<C: sea_orm::ConnectionTrait>(
    db: &C,
    changes: impl IntoIterator<Item = Change>,
) -> anyhow::Result<Write> {
    let changes: Vec<Change> = changes.into_iter().collect();
    if let Some(change) = changes.iter().find(|change| {
        change.pkg_id.is_some()
            && change.value.is_some()
            && change.setting.meta().scope == Scope::Global
    }) {
        return Ok(Write::GlobalOnly(change.setting));
    }

    let mut inserts = Vec::new();
    let mut removals = sea_orm::Condition::any();
    let mut any_removal = false;

    for Change {
        setting,
        pkg_id,
        value,
    } in changes
    {
        let key = setting.meta().key;
        // Stored, an empty value that inherits would outrank what it means to
        // inherit; it is the same as none.
        let value = value.filter(|value| !(value.is_empty() && setting.empty_inherits()));
        match value {
            Some(v) => inserts.push(settings::ActiveModel {
                key: Set(key.to_string()),
                pkg_id: Set(settings::scope(pkg_id)),
                value: Set(Some(v)),
                ..Default::default()
            }),
            None => {
                any_removal = true;
                removals = removals.add(
                    sea_orm::Condition::all()
                        .add(settings::Column::Key.eq(key))
                        .add(settings::Column::PkgId.eq(settings::scope(pkg_id))),
                );
            }
        }
    }

    if any_removal {
        settings::Entity::delete_many()
            .filter(removals)
            .exec(db)
            .await?;
    }
    if !inserts.is_empty() {
        settings::Entity::insert_many(inserts)
            .on_conflict(
                sea_orm::sea_query::OnConflict::columns([
                    settings::Column::Key,
                    settings::Column::PkgId,
                ])
                .update_column(settings::Column::Value)
                .to_owned(),
            )
            .exec(db)
            .await?;
    }
    Ok(Write::Written)
}

#[cfg(test)]
mod tests {
    use super::{
        ByteSize, Change, Origin, ParseSetting, Seconds, Stored, Unparsed, get, key, write,
    };
    use aurcache_common::build_state::BuildState;
    use aurcache_common::server_env::Var;
    use aurcache_common::settings::{Setting, SettingSource};
    use aurcache_db::migration::Migrator;
    use aurcache_db::packages::{self, SourceData};
    use sea_orm::{ActiveModelTrait, Database, DatabaseConnection, Set};
    use sea_orm_migration::MigratorTrait;

    async fn db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        Migrator::up(&db, None).await.unwrap();
        db
    }

    #[tokio::test]
    async fn unavailable_storage_is_not_a_default_setting() {
        let db = db().await;
        db.clone().close().await.unwrap();
        assert!(get(&db, key::MAX_ARTIFACT_SIZE, Some(1)).await.is_err());
        assert!(
            super::raw(&db, Setting::MaxArtifactSize, None)
                .await
                .is_err()
        );
        assert!(super::all(&db, None).await.is_err());
    }

    /// A package value for a setting packages cannot override is not read,
    /// so the answer is the one the server actually uses.
    #[tokio::test]
    async fn a_global_setting_ignores_a_package_value() {
        let db = db().await;
        write(
            &db,
            [Change {
                setting: Setting::VersionCheckInterval,
                pkg_id: Some(1),
                value: Some("2h".to_string()),
            }],
        )
        .await
        .unwrap();
        let entry = get(&db, key::VERSION_CHECK_INTERVAL, Some(1))
            .await
            .unwrap();
        assert_eq!(entry.source, SettingSource::Default);
    }

    /// One a package may override is read for it.
    #[tokio::test]
    async fn a_package_setting_reads_the_package_value() {
        let db = db().await;
        write(
            &db,
            [Change {
                setting: Setting::MaxArtifactSize,
                pkg_id: Some(1),
                value: Some("40G".to_string()),
            }],
        )
        .await
        .unwrap();
        let entry = get(&db, key::MAX_ARTIFACT_SIZE, Some(1)).await.unwrap();
        assert_eq!(entry.source, SettingSource::Package);
    }

    /// A package keeps its build tree only when it opts in, and one opting in
    /// leaves every other package off.
    #[tokio::test]
    async fn a_persistent_build_tree_is_opt_in() {
        let db = db().await;
        let entry = get(&db, key::PERSISTENT_BUILDDIR, Some(1)).await.unwrap();
        assert!(!entry.value);
        assert_eq!(entry.source, SettingSource::Default);

        write(
            &db,
            [Change {
                setting: Setting::PersistentBuilddir,
                pkg_id: Some(1),
                value: Some("true".to_string()),
            }],
        )
        .await
        .unwrap();
        let entry = get(&db, key::PERSISTENT_BUILDDIR, Some(1)).await.unwrap();
        assert!(entry.value);
        assert_eq!(entry.source, SettingSource::Package);
        let other = get(&db, key::PERSISTENT_BUILDDIR, Some(2)).await.unwrap();
        assert!(!other.value, "one package opting in leaves the rest off");
    }

    /// The whole page and one setting at a time give the same answers: they
    /// share one resolver, over one read.
    #[tokio::test]
    async fn all_agrees_with_get() {
        let db = db().await;
        write(
            &db,
            [
                Change {
                    setting: Setting::MaxArtifactSize,
                    pkg_id: Some(1),
                    value: Some("40G".to_string()),
                },
                Change {
                    setting: Setting::MaxArtifactSize,
                    pkg_id: None,
                    value: Some("2G".to_string()),
                },
                Change {
                    setting: Setting::DateFormat,
                    pkg_id: None,
                    value: Some("%Y".to_string()),
                },
            ],
        )
        .await
        .unwrap();
        for pkg_id in [None, Some(1), Some(2)] {
            let page = super::all(&db, pkg_id).await.unwrap();
            let size = get(&db, key::MAX_ARTIFACT_SIZE, pkg_id).await.unwrap();
            assert_eq!(page.max_artifact_size.value, size.value.0);
            assert_eq!(page.max_artifact_size.source, size.source);
            let date = get(&db, key::DATE_FORMAT, pkg_id).await.unwrap();
            assert_eq!(page.date_format.value, date.value);
            assert_eq!(page.date_format.source, SettingSource::Global);
        }
        let package = super::all(&db, Some(1)).await.unwrap();
        assert_eq!(package.max_artifact_size.source, SettingSource::Package);
        let other = super::all(&db, Some(2)).await.unwrap();
        assert_eq!(other.max_artifact_size.source, SettingSource::Global);
    }

    /// The worker's own key by default; a server-wide name reaches every
    /// package, and a package's own name outranks it.
    #[tokio::test]
    async fn the_ssh_key_is_the_default_until_another_is_named() {
        let db = db().await;
        let unset = get(&db, key::BUILD_SSH_KEY, Some(1)).await.unwrap();
        assert_eq!(unset.value.0, "default");
        assert_eq!(unset.source, SettingSource::Default);

        write(
            &db,
            [
                Change {
                    setting: Setting::BuildSshKey,
                    pkg_id: None,
                    value: Some("gitlab".to_string()),
                },
                Change {
                    setting: Setting::BuildSshKey,
                    pkg_id: Some(2),
                    value: Some("epic".to_string()),
                },
            ],
        )
        .await
        .unwrap();
        let global = get(&db, key::BUILD_SSH_KEY, Some(1)).await.unwrap();
        assert_eq!(global.value.0, "gitlab");
        assert_eq!(global.source, SettingSource::Global);
        let own = get(&db, key::BUILD_SSH_KEY, Some(2)).await.unwrap();
        assert_eq!(own.value.0, "epic");
        assert_eq!(own.source, SettingSource::Package);
        let all = super::all(&db, Some(2)).await.unwrap().build_ssh_key;
        assert_eq!(all.value, "epic");
        assert_eq!(all.source, SettingSource::Package);
    }

    /// An empty value sets nothing: written, it removes the value stored, so
    /// a package's inherits the server's, and the server's the default,
    /// whether read alone or with every setting.
    #[tokio::test]
    async fn an_empty_ssh_key_inherits_at_each_level() {
        let db = db().await;
        let set = |pkg_id, value: &str| Change {
            setting: Setting::BuildSshKey,
            pkg_id,
            value: Some(value.to_string()),
        };

        write(&db, [set(None, "epic"), set(Some(1), "gitlab")])
            .await
            .unwrap();
        write(&db, [set(None, ""), set(Some(1), "")]).await.unwrap();
        for entry in [
            get(&db, key::BUILD_SSH_KEY, Some(1)).await.unwrap(),
            get(&db, key::BUILD_SSH_KEY, None).await.unwrap(),
        ] {
            assert_eq!(entry.value.0, "default");
            assert_eq!(entry.source, SettingSource::Default);
        }

        write(&db, [set(None, "gitlab")]).await.unwrap();
        let inherited = get(&db, key::BUILD_SSH_KEY, Some(1)).await.unwrap();
        assert_eq!(inherited.value.0, "gitlab");
        assert_eq!(inherited.source, SettingSource::Global);
        let all = super::all(&db, Some(1)).await.unwrap().build_ssh_key;
        assert_eq!(all.value, "gitlab");
        assert_eq!(all.source, SettingSource::Global);
    }

    /// `auto` unless set; then a package's own value, the environment, the
    /// server's value, in that order. The environment's value is given, not
    /// set: another test resolves this setting at the same time.
    #[tokio::test]
    async fn the_local_network_setting_resolves_package_env_global_default() {
        use aurcache_common::settings::{LocalNetworkMode, SettingsEntry};
        let db = db().await;
        let entry = |value, source| SettingsEntry { value, source };
        let read = |pkg_id, env: Option<&str>| {
            let db = db.clone();
            let env = env.map(str::to_string);
            async move {
                let stored = super::Stored::one(&db, Setting::BuildLocalNetwork, pkg_id)
                    .await
                    .unwrap();
                super::resolve_with_env(&stored, key::BUILD_LOCAL_NETWORK, env)
            }
        };
        assert_eq!(
            read(Some(1), None).await,
            entry(LocalNetworkMode::Auto, SettingSource::Default)
        );

        let set = |pkg_id, value: &str| Change {
            setting: Setting::BuildLocalNetwork,
            pkg_id,
            value: Some(value.to_string()),
        };
        write(&db, [set(None, "off"), set(Some(2), "on")])
            .await
            .unwrap();
        assert_eq!(
            read(Some(1), None).await,
            entry(LocalNetworkMode::Off, SettingSource::Global)
        );
        assert_eq!(
            read(Some(1), Some("on")).await,
            entry(LocalNetworkMode::On, SettingSource::Env)
        );
        assert_eq!(
            read(Some(2), Some("off")).await,
            entry(LocalNetworkMode::On, SettingSource::Package)
        );
        write(&db, [set(Some(2), "off")]).await.unwrap();
        assert_eq!(
            read(Some(2), Some("on")).await,
            entry(LocalNetworkMode::Off, SettingSource::Package)
        );
        assert_eq!(
            super::all(&db, Some(1)).await.unwrap().build_local_network,
            entry(LocalNetworkMode::Off, SettingSource::Global)
        );
    }

    /// A value that is no key name -- in the environment, or stored before
    /// the API checked it -- reads as the default, rather than reaching a
    /// worker.
    #[tokio::test]
    async fn an_ssh_key_setting_that_is_no_name_reads_as_the_default() {
        let db = db().await;
        write(
            &db,
            [Change {
                setting: Setting::BuildSshKey,
                pkg_id: None,
                value: Some("/run/secrets/key".to_string()),
            }],
        )
        .await
        .unwrap();
        let entry = get(&db, key::BUILD_SSH_KEY, Some(1)).await.unwrap();
        assert_eq!(entry.value.0, "default");
        assert_eq!(entry.source, SettingSource::Global);
        assert_eq!(
            super::all(&db, Some(1)).await.unwrap().build_ssh_key.value,
            "default"
        );
    }

    /// The warning for `value` of `setting` from `origin`, with what its type
    /// says it expected.
    fn warning<T: ParseSetting>(setting: Setting, origin: Origin<'_>, value: &str) -> String {
        let expected = T::parse_setting(value)
            .err()
            .expect("a value that does not parse");
        Unparsed {
            setting,
            origin,
            value,
            expected: &expected,
        }
        .to_string()
    }

    #[test]
    fn an_environment_value_is_fixed_in_the_environment() {
        assert_eq!(
            warning::<Seconds>(
                Setting::JobTimeout,
                Origin::Env(Var("JOB_TIMEOUT")),
                "an hour"
            ),
            "JOB_TIMEOUT is \"an hour\": expected a duration above zero such as 1h. The server \
             uses the built-in default, 1h. Set JOB_TIMEOUT to a valid value, or unset it."
        );
    }

    /// Named by its pkgbase: no page shows a package's id.
    #[test]
    fn a_package_value_is_fixed_in_the_packages_build_config() {
        assert_eq!(
            warning::<Seconds>(Setting::JobTimeout, Origin::Package { pkgbase: "foo" }, "0"),
            "The job_timeout of package foo is \"0\": expected a duration above zero such as \
             1h. The server uses the built-in default, 1h. Change or reset it in the Build config \
             of foo."
        );
    }

    /// No page shows a package's id, so the warning does not send the
    /// operator to one.
    #[test]
    fn a_value_of_a_deleted_package_is_harmless() {
        assert_eq!(
            warning::<Seconds>(
                Setting::JobTimeout,
                Origin::DeletedPackage { pkg_id: 7 },
                "0"
            ),
            "The job_timeout stored for the deleted package #7 is \"0\": expected a duration \
             above zero such as 1h. The server uses the built-in default, 1h. The value is \
             harmless, because nothing builds that package any more."
        );
    }

    #[test]
    fn a_server_value_is_fixed_on_the_settings_page() {
        assert_eq!(
            warning::<ByteSize>(Setting::MaxArtifactSize, Origin::Server, "40 gigs"),
            "The server's max_artifact_size is \"40 gigs\": expected a size above zero such as \
             20G. The server uses the built-in default, 20G. Change or reset it on the Settings \
             page."
        );
    }

    /// No page shows the server's value of this one, so only the API can
    /// reset it.
    #[test]
    fn a_server_value_that_no_page_shows_is_reset_through_the_cli() {
        assert_eq!(
            warning::<bool>(Setting::PersistentBuilddir, Origin::Server, "sometimes"),
            "The server's persistent_builddir is \"sometimes\": expected true or false (or \
             yes/no, on/off, 1/0). The server uses the built-in default, false. Reset it with \
             `aurcli raw DELETE /settings/persistent_builddir`."
        );
    }

    #[test]
    fn a_local_network_value_names_the_three_choices() {
        use aurcache_common::settings::LocalNetworkMode;
        assert_eq!(
            warning::<LocalNetworkMode>(Setting::BuildLocalNetwork, Origin::Server, "yes"),
            "The server's build_local_network is \"yes\": expected auto, on or off. The server \
             uses the built-in default, auto. Change or reset it on the Settings page."
        );
    }

    /// The package's name comes with its values, for the warning to name it.
    #[tokio::test]
    async fn a_package_value_is_read_with_the_packages_name() {
        let db = db().await;
        let pkg_id = packages::ActiveModel {
            name: Set("foo".to_string()),
            status: Set(BuildState::Successful),
            out_of_date: Set(false),
            build_flags: Set(Default::default()),
            platforms: Set("x86_64".parse().unwrap()),
            source_data: Set(SourceData::Aur {
                name: "foo".to_string(),
            }),
            directly_requested: Set(true),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap()
        .id;
        write(
            &db,
            [
                Change {
                    setting: Setting::JobTimeout,
                    pkg_id: Some(pkg_id),
                    value: Some("0".to_string()),
                },
                Change {
                    setting: Setting::JobTimeout,
                    pkg_id: None,
                    value: Some("2h".to_string()),
                },
            ],
        )
        .await
        .unwrap();
        let stored = Stored::one(&db, Setting::JobTimeout, Some(pkg_id))
            .await
            .unwrap();
        assert_eq!(stored.pkgbase.as_deref(), Some("foo"));
        assert_eq!(
            stored.package.get("job_timeout").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            stored.global.get("job_timeout").map(String::as_str),
            Some("2h")
        );
        let server = Stored::one(&db, Setting::JobTimeout, None).await.unwrap();
        assert_eq!(server.pkgbase, None);
    }
}
