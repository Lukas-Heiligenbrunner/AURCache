use crate::aur::AURApi;
use crate::auth::{OauthUserInfo, oauth_callback, oauth_login};
use crate::backend::build_api;
use crate::custom_file_server::CustomFileServer;
#[cfg(feature = "static")]
use crate::embed::CustomHandler;
use crate::listen::ListenAddresses;
pub use crate::utils::config::OAuthSettings;
use crate::utils::config::{allowed_users, oauth_from_env};
use crate::utils::failed_requests::{FailedRequests, plain_status};
use crate::worker::RepoTemplate;
use aurcache_activitylog::activity_utils::ActivityLog;
use aurcache_common::server_env::OAUTH_ALLOWED_USERS;
use aurcache_utils::repository::Repository;
use aurcache_utils::services::Services;
use aurcache_utils::snapshot::SnapshotStore;
use aurcache_utils::worker_enroll::EnrollmentPolicy;
use rocket::config::SecretKey;
use rocket::fairing::AdHoc;
use rocket::figment::Profile;
use rocket::http::private::cookie::Key;
use rocket::shield::{Hsts, Shield};
use rocket::{Config, catchers, routes};
use rocket_async_compression::{Compression, Level};
use rocket_oauth2::HyperRustlsAdapter;
use sea_orm::DatabaseConnection;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use utoipa::openapi::security::{AuthorizationCode, Flow, OAuth2, Scopes};
use utoipa::{Modify, OpenApi, openapi::security::SecurityScheme};
use utoipa_redoc::{Redoc, Servable as _};
use utoipa_scalar::{Scalar, Servable as _};

/// The shortest `SECRET_KEY`, in bytes, that Rocket derives a key from.
const MIN_SECRET_KEY_BYTES: usize = 32;
/// The length, in bytes, from which Rocket uses a `SECRET_KEY` as the key itself.
const MASTER_KEY_BYTES: usize = 64;

/// What `SECRET_KEY` gives the key that signs the OAuth session cookies.
#[derive(Debug, PartialEq)]
enum SessionKey {
    Configured(SecretKey),
    /// Not set, or empty.
    Missing,
    /// Shorter than [`MIN_SECRET_KEY_BYTES`]: its length in bytes.
    TooShort(usize),
}

impl SessionKey {
    /// The key from the raw bytes of `SECRET_KEY`, not decoded as base64 or
    /// hex: a value already set must keep the key that it gives.
    fn from_value(value: Option<&[u8]>) -> Self {
        match value {
            None | Some([]) => Self::Missing,
            Some(bytes) if bytes.len() >= MASTER_KEY_BYTES => {
                Self::Configured(SecretKey::from(bytes))
            }
            Some(bytes) if bytes.len() >= MIN_SECRET_KEY_BYTES => {
                Self::Configured(SecretKey::derive_from(bytes))
            }
            Some(bytes) => Self::TooShort(bytes.len()),
        }
    }
}

/// How to set `SECRET_KEY`, said by every warning about it.
const SECRET_KEY_FIX: &str = "To keep sign-ins across restarts, set SECRET_KEY to 32 or more random \
     characters. The output of `openssl rand -base64 32` is a good value.";

const MISSING_KEY_PROBLEM: &str = "SECRET_KEY is not set.";

/// The problem with a `SECRET_KEY` of `len` bytes, too short for a key.
fn short_key_problem(len: usize) -> String {
    format!(
        "SECRET_KEY is too short for a key: it has {len} bytes, and a key needs \
         {MIN_SECRET_KEY_BYTES} or more."
    )
}

/// The effect of `problem` with OAuth, and how to fix it.
fn sign_in_message(problem: &str) -> String {
    format!(
        "{problem} So the server makes a new key at each start, and users must sign in again \
         after each restart. {SECRET_KEY_FIX}"
    )
}

/// The effect of `problem` without OAuth.
fn unused_key_message(problem: &str) -> String {
    format!(
        "{problem} So the server makes a new key at each start. Only OAuth sign-in uses this \
         key, and OAuth is not configured."
    )
}

/// The key that signs the API listener's private cookies: the OAuth session
/// and the state of a sign-in in progress. Without OAuth, nothing uses it.
fn session_key(is_oauth_enabled: bool) -> SecretKey {
    let value = aurcache_common::server_env::SECRET_KEY.get_os();
    let problem = match SessionKey::from_value(value.as_ref().map(|v| v.as_encoded_bytes())) {
        SessionKey::Configured(key) => return key,
        SessionKey::Missing => MISSING_KEY_PROBLEM.to_owned(),
        SessionKey::TooShort(len) => short_key_problem(len),
    };
    if is_oauth_enabled {
        warn!("{}", sign_in_message(&problem));
    } else {
        info!("{}", unused_key_message(&problem));
    }
    random_key()
}

/// A new random key: for the listeners that set no cookies, and for the API
/// listener when `SECRET_KEY` gives no key. Rocket refuses to launch a
/// release build without a key.
fn random_key() -> SecretKey {
    SecretKey::from(
        Key::try_generate()
            .expect("no secure RNG available to generate a cookie key")
            .master(),
    )
}

/// Rocket's default Shield for a TLS listener, with the HSTS policy that
/// Rocket enables by itself outside the debug profile. Rocket warns when it
/// enables that policy, but not when the Shield already has it.
fn tls_shield(profile: &Profile) -> Shield {
    let shield = Shield::default();
    if *profile == Config::DEBUG_PROFILE {
        return shield;
    }
    shield.enable(Hsts::default())
}

/// Build the mutual-TLS configuration for the worker protocol port: a server
/// certificate issued by the internal CA, with client certificates optional
/// (`mandatory = false`) so enrollment endpoints remain reachable without one.
fn worker_tls_config(ca: &aurcache_ca::Ca, address: IpAddr) -> Option<rocket::config::TlsConfig> {
    use rocket::config::{MutualTls, TlsConfig};

    let configured = aurcache_common::server_env::AURCACHE_TLS_SANS.get().ok();
    let sans = server_sans(configured.as_deref(), address);

    let aurcache_ca::ServerCert { cert_pem, key_pem } = match ca.issue_server_cert(sans) {
        Ok(cert) => cert,
        Err(e) => {
            error!("Failed to issue server certificate, TLS disabled: {e}");
            return None;
        }
    };
    let ca_pem = ca.ca_cert_pem().as_bytes().to_vec();

    let tls = TlsConfig::from_bytes(cert_pem.as_bytes(), key_pem.as_bytes())
        .with_mutual(MutualTls::from_bytes(&ca_pem).mandatory(false));
    Some(tls)
}

/// The names the worker listener's certificate is valid for:
/// `AURCACHE_TLS_SANS`, else `localhost`.
///
/// A listener bound to one address can only be reached at that address, so it
/// is added when the list does not have it already: a worker dialling the
/// address itself then verifies the certificate without the operator having
/// to repeat it. Binding every interface adds nothing, since no worker dials
/// `0.0.0.0` or `::`.
fn server_sans(configured: Option<&str>, address: IpAddr) -> Vec<String> {
    let mut sans: Vec<String> = configured
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if sans.is_empty() {
        sans.push("localhost".to_string());
    }
    let listed = sans
        .iter()
        .any(|san| san.parse::<IpAddr>().is_ok_and(|ip| ip == address));
    if !address.is_unspecified() && !listed {
        sans.push(address.to_string());
    }
    sans
}

/// Where the worker CA lives, supplied by the binary.
///
/// The CA is files on disk rather than rows, and only the binary resolves where
/// -- `AURCACHE_CA_DIR`, or `./data/ca`. Dump and restore both move those files,
/// so both need to be told where they are.
#[derive(Debug, Clone)]
pub struct CaDirectory(pub std::path::PathBuf);

/// The running server's release version, supplied by the binary.
///
/// Only the `aurcache` crate carries a meaningful version; the library crates
/// are unversioned and would report `0.0.0`. A dump records which AURCache
/// wrote it, so it has to be the real one.
#[derive(Debug, Clone)]
pub struct ServerVersion(pub String);

/// The API's OpenAPI document, served at `/docs` and `/redoc`.
#[derive(OpenApi)]
#[openapi(
    nest(
        (path = "/api", api = AURApi, tags = ["AUR"]),
        (path = "/api", api = crate::auth::AuthApi, tags = ["Auth"]),
        (path = "/api", api = crate::build::BuildApi, tags = ["Build"]),
        (path = "/api", api = crate::health::HealthApi, tags = ["Health"]),
        (path = "/api", api = crate::repo::RepoApi, tags = ["Repo"]),
        (path = "/api", api = crate::ssh::SshApi, tags = ["SSH"]),
        (path = "/api", api = crate::package::PackageApi, tags = ["Package"]),
        (path = "/api", api = crate::upload::UploadApi, tags = ["Package"]),
        (path = "/api", api = crate::stats::StatsApi, tags = ["Stats"]),
        (path = "/api", api = crate::dump::DumpApi, tags = ["Dump"]),
        (path = "/api", api = crate::log::LogApi, tags = ["Log"]),
        (path = "/api", api = crate::settings::SettingsApi, tags = ["Settings"]),
        (path = "/api", api = crate::worker::WorkerApi, tags = ["Worker"]),
    ),
    tags(
        (name = "AUR", description = "AUR management endpoints."),
        (name = "Build", description = "Build management endpoints."),
        (name = "Auth", description = "Authentication"),
        (name = "Health", description = "Health endpoints"),
        (name = "Package", description = "Package management endpoints."),
        (name = "Stats", description = "Statistics endpoints."),
        (name = "Repo", description = "How the pacman repository is published."),
        (name = "SSH", description = "The server's SSH key for cloning package sources."),
        (name = "Dump", description = "Exporting and restoring the instance's authored state."),
        (name = "Log", description = "The activity log."),
        (name = "Settings", description = "Settings endpoints."),
        (name = "Worker", description = "Remote build worker protocol and management."),
    ),
    modifiers(&SecurityAddon)
)]
pub struct ApiDoc;

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let (Some(components), Ok(oauth)) = (openapi.components.as_mut(), oauth_from_env()) else {
            return;
        };
        let oauth_config = oauth.config;
        components.add_security_scheme(
            "openid_connect",
            SecurityScheme::OAuth2(OAuth2::new([Flow::AuthorizationCode(
                AuthorizationCode::new(
                    oauth_config.provider().auth_uri(),
                    oauth_config.provider().token_uri(),
                    Scopes::new(),
                ),
            )])),
        );
    }
}

/// Start the human-facing API/UI listener on `listen.api`.
///
/// `services` carries the process-wide [`SnapshotStore`]; it must be the same
/// instance handed to the schedulers and the worker listener so every path
/// shares one set of on-disk git checkouts (see `main.rs`).
///
/// `listen` is managed as a whole: the API tells clients where the other two
/// listeners are, the repository's port and the worker protocol's.
#[must_use]
pub fn init_api(
    services: Services,
    version: ServerVersion,
    ca_dir: CaDirectory,
    listen: ListenAddresses,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let oauth = oauth_from_env().ok();

        let config = Config {
            address: listen.api.ip(),
            port: listen.api.port(),
            secret_key: session_key(oauth.is_some()),
            ..Default::default()
        };

        // An allowlist restricts who may *sign in*, so it does nothing at all
        // without OAuth: every request is already authenticated when OAuth is
        // off. Said out loud, because the mistake looks exactly like a working
        // restriction from the outside -- the server simply lets everyone in.
        if oauth.is_none() && allowed_users().is_some() {
            tracing::warn!(
                "{OAUTH_ALLOWED_USERS} is set but OAuth is not configured, so it restricts nothing \
                 and this instance is open to everyone. Configure the OAUTH_* variables to \
                 enforce it."
            );
        }

        let mut rock = rocket::custom(config)
            // Compress here rather than only at whatever proxy is in front.
            //
            // A build log is the most compressible thing this server sends and
            // the largest: unreal-engine's reached 4.3 MB, which a phone on a
            // mobile connection could not fetch before the request timed out.
            // It compresses about 11x.
            //
            // Doing it in the application rather than in the reverse proxy
            // matters for two reasons. A deployment may have no proxy at all,
            // and where there is one it is often somewhere else entirely --
            // this instance reaches its proxy over a WireGuard tunnel, so
            // compressing at the proxy still drags the uncompressed body across
            // the wire. A proxy that compresses as well simply passes an
            // already-encoded response through.
            //
            // The repository file server is a separate Rocket (`init_repo`), so
            // this cannot touch package downloads -- which are `.pkg.tar.zst`
            // and must never be re-compressed. The fairing's own defaults also
            // skip images, video, archives and `text/event-stream`.
            .attach(Compression::with_level(Level::Precise(4)))
            .attach(FailedRequests)
            .register("/", catchers![plain_status])
            .manage(services.db.clone())
            .manage::<Option<OAuthSettings>>(oauth.as_ref().map(|oauth| oauth.settings.clone()))
            // Also managed on their own: a route that needs one of them says
            // so, rather than asking for the bundle and using a field.
            .manage(Arc::clone(&services.store))
            .manage(services)
            .manage(version)
            .manage(ca_dir)
            .manage(listen)
            .mount("/api/", build_api())
            .mount("/api/", crate::worker::worker_admin_routes())
            .mount("/", Scalar::with_url("/docs", ApiDoc::openapi()))
            .mount("/", Redoc::with_url("/redoc", ApiDoc::openapi()));

        if let Some(oauth) = oauth {
            let oauth_config = oauth.config;
            rock = rock
                .mount("/api/", routes![oauth_login, oauth_callback])
                .attach(AdHoc::on_ignite("OAuth Config", |rocket| async {
                    rocket.attach(rocket_oauth2::OAuth2::<OauthUserInfo>::custom(
                        HyperRustlsAdapter::default(),
                        oauth_config,
                    ))
                }));
        }

        #[cfg(feature = "static")]
        let rock = rock.mount("/", CustomHandler);

        info!("Starting the API and web UI on {}", listen.api);
        let rock = rock.launch().await;
        match rock {
            Ok(_) => info!("Rocket shut down gracefully."),
            Err(err) => error!("Rocket had an error: {err}"),
        }
    })
}

/// Dedicated remote-worker protocol listener: HTTPS with **optional** mutual TLS
/// on `listen.worker`. Enrollment endpoints are reachable
/// without a client certificate; job endpoints require an approved worker's
/// certificate. This is intentionally separate from [`init_api`] so the
/// human-facing API/UI need no TLS of their own (front them with a reverse proxy
/// if desired) while worker mTLS is scoped to exactly this surface.
///
/// If a server certificate cannot be issued from the internal CA, the listener
/// is not started and a warning is logged (workers will be unable to connect).
///
/// `store` is the process-wide [`SnapshotStore`], shared with [`init_api`] and
/// the schedulers: job descriptors built during `claim` resolve sources through
/// the same on-disk checkouts the version-check loop maintains, so the two never
/// race on (or duplicate) a clone of the same package.
///
/// `listen.repo` gives the port the `[repo]` section workers are sent falls
/// back to when `AURCACHE_PUBLIC_URL` names none.
#[must_use]
pub fn init_worker_api(
    db: DatabaseConnection,
    ca: aurcache_ca::Ca,
    store: Arc<SnapshotStore>,
    repo: Arc<Repository>,
    activity: ActivityLog,
    listen: ListenAddresses,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Some(tls) = worker_tls_config(&ca, listen.worker.ip()) else {
            error!("Worker TLS could not be configured; worker protocol listener disabled");
            // Parked rather than returned: the server runs for as long as every
            // one of its tasks does, and the API and the repository are still
            // worth serving without workers.
            return std::future::pending().await;
        };

        let config = Config {
            address: listen.worker.ip(),
            port: listen.worker.port(),
            secret_key: random_key(),
            tls: Some(tls),
            ..Default::default()
        };

        info!(
            "Starting remote-worker mTLS protocol listener on {}",
            listen.worker
        );
        let rocket = rocket::custom(config);
        // Browsers ignore the HSTS header here: they do not trust the
        // internal CA.
        let shield = tls_shield(rocket.figment().profile());
        let launch_result = rocket
            // A worker enrolling or being auto-approved is worth a line in the
            // log, and this listener is where both happen.
            .manage(activity)
            .attach(shield)
            .attach(FailedRequests)
            .register("/", catchers![plain_status])
            .manage(db)
            .manage(ca)
            .manage(store)
            .manage(RepoTemplate::new(listen.repo.port(), repo.name()))
            .manage(repo)
            .manage(crate::worker::AgreedProtocols::default())
            .manage(EnrollmentPolicy::from_env())
            .mount("/api/", crate::worker::worker_protocol_routes())
            .launch()
            .await;
        match launch_result {
            Ok(_) => info!("Worker protocol listener shut down gracefully."),
            Err(err) => error!("Worker protocol listener had an error: {err}"),
        }
    })
}

/// Start the pacman repository's file server on `address`.
#[must_use]
pub fn init_repo(repo: Arc<Repository>, address: SocketAddr) -> JoinHandle<()> {
    tokio::spawn(async move {
        let config = Config {
            address: address.ip(),
            port: address.port(),
            secret_key: random_key(),
            ..Default::default()
        };

        info!("Starting the pacman repository on {address}");
        let launch_result = rocket::custom(config)
            // A missing signature is a 404 pacman expects, so it is not
            // logged; it gets an answer without Rocket warning for each one.
            .register("/", catchers![plain_status])
            .mount("/", CustomFileServer::new(repo.root()))
            .launch()
            .await;
        match launch_result {
            Ok(_) => info!("Rocket shut down gracefully."),
            Err(err) => error!("Rocket had an error: {err}"),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ApiDoc, Config, Hsts, MISSING_KEY_PROBLEM, SecretKey, SessionKey, short_key_problem,
        sign_in_message, tls_shield, unused_key_message,
    };
    use utoipa::OpenApi as _;

    /// What `openssl rand -base64 32` prints: 44 characters.
    const OPENSSL_EXAMPLE: &str = "q3Jf0m2V8yXw1L5pZ9nC4tR7uE6aH0bK2sD8gF1jM3o=";

    /// The first `len` bytes of a value made of `OPENSSL_EXAMPLE` repeated.
    fn value_of(len: usize) -> Vec<u8> {
        OPENSSL_EXAMPLE.repeat(2).as_bytes()[..len].to_vec()
    }

    #[test]
    fn the_suggested_value_gives_a_key() {
        assert_eq!(OPENSSL_EXAMPLE.len(), 44);
        assert_eq!(
            SessionKey::from_value(Some(OPENSSL_EXAMPLE.as_bytes())),
            SessionKey::Configured(SecretKey::derive_from(OPENSSL_EXAMPLE.as_bytes()))
        );
    }

    #[test]
    fn a_value_of_32_to_63_bytes_derives_a_key() {
        for len in [32, 63] {
            let value = value_of(len);
            assert_eq!(
                SessionKey::from_value(Some(value.as_slice())),
                SessionKey::Configured(SecretKey::derive_from(&value)),
                "{len} bytes"
            );
        }
    }

    /// A value of 64 bytes or more is the key itself, as in 0.6.0, so a
    /// value already in use keeps the same key.
    #[test]
    fn a_value_of_64_bytes_or_more_is_the_key_itself() {
        for len in [64, 88] {
            let value = value_of(len);
            assert_eq!(
                SessionKey::from_value(Some(value.as_slice())),
                SessionKey::Configured(SecretKey::from(value.as_slice())),
                "{len} bytes"
            );
        }
    }

    #[test]
    fn a_short_empty_or_missing_value_gives_no_key() {
        assert_eq!(
            SessionKey::from_value(Some(value_of(31).as_slice())),
            SessionKey::TooShort(31)
        );
        assert_eq!(SessionKey::from_value(Some(&[])), SessionKey::Missing);
        assert_eq!(SessionKey::from_value(None), SessionKey::Missing);
    }

    #[test]
    fn the_messages_say_how_to_fix_the_key() {
        let short = short_key_problem(12);
        assert!(short.contains("it has 12 bytes"), "{short}");
        for problem in [MISSING_KEY_PROBLEM, short.as_str()] {
            let message = sign_in_message(problem);
            assert!(message.starts_with(problem), "{message}");
            assert!(message.contains("set SECRET_KEY"), "{message}");
            assert!(message.contains("`openssl rand -base64 32`"), "{message}");
            assert!(unused_key_message(problem).starts_with(problem));
        }
    }

    /// Rocket enables HSTS by itself on a TLS listener only outside the debug
    /// profile, and the worker listener does the same.
    #[test]
    fn the_tls_shield_enables_hsts_outside_the_debug_profile() {
        assert!(!tls_shield(&Config::DEBUG_PROFILE).is_enabled::<Hsts>());
        assert!(tls_shield(&Config::RELEASE_PROFILE).is_enabled::<Hsts>());
    }

    /// The document `/docs` serves builds, and carries the routes whose
    /// bodies are not JSON -- the ones easiest to leave out.
    #[test]
    fn the_openapi_document_describes_restore() {
        let spec = ApiDoc::openapi();
        let restore = spec
            .paths
            .paths
            .get("/api/restore")
            .and_then(|item| item.post.as_ref())
            .expect("POST /api/restore is documented");
        assert!(restore.request_body.is_some(), "restore documents its body");
        assert!(
            spec.paths.paths.contains_key("/api/restore/{id}"),
            "restore progress is documented"
        );
        serde_json::to_string(&spec).expect("the document serialises");
    }
}

#[cfg(test)]
mod san_tests {
    use super::server_sans;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    const ANY: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

    #[test]
    fn every_interface_keeps_the_list_as_configured() {
        assert_eq!(server_sans(None, ANY), ["localhost"]);
        assert_eq!(server_sans(Some(" , "), ANY), ["localhost"]);
        assert_eq!(
            server_sans(Some("aur.example.com, localhost"), ANY),
            ["aur.example.com", "localhost"]
        );
        assert_eq!(
            server_sans(None, IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
            ["localhost"]
        );
    }

    #[test]
    fn one_address_is_added_to_the_list() {
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(server_sans(None, lan), ["localhost", "192.168.1.20"]);
        assert_eq!(
            server_sans(Some("aur.example.com"), lan),
            ["aur.example.com", "192.168.1.20"]
        );
        let v6: IpAddr = "fd00::20".parse().unwrap();
        assert_eq!(server_sans(None, v6), ["localhost", "fd00::20"]);
    }

    /// Written another way it is still the same address, and listed once.
    #[test]
    fn an_address_already_listed_is_not_repeated() {
        let v6: IpAddr = "fd00::20".parse().unwrap();
        assert_eq!(
            server_sans(Some("fd00:0::20,aur.example.com"), v6),
            ["fd00:0::20", "aur.example.com"]
        );
    }
}
