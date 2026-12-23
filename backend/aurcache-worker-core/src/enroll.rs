//! Enrollment lifecycle: pin the server CA, submit a CSR, wait for approval,
//! persist the signed certificate, and hand back an authenticated client.

use anyhow::{Context, Result};
use aurcache_common::api::worker::ApprovalStatus;
use aurcache_common::worker::{PROTOCOLS, RegisterRequest, RegisterStatus};
use std::time::Duration;

use crate::client::{ClientIdentity, Incompatible, Lease, WorkerClient, fetch_and_pin_ca};
use crate::config::CoreConfig;
use crate::identity::Identity;
use crate::repo::RepoSection;

/// Drop the CSR into the shared enrollment volume so a co-located backend can
/// auto-approve this worker (bundled single-host topology). Best-effort.
pub fn publish_csr_to_enrollment_dir(cfg: &CoreConfig, fingerprint: &str, csr_pem: &str) {
    let dir = &cfg.enrollment_dir;
    if let Err(e) = std::fs::create_dir_all(dir) {
        tracing::debug!("enrollment dir {} unavailable: {e}", dir.display());
        return;
    }
    let path = dir.join(format!("{fingerprint}.csr"));
    match std::fs::write(&path, csr_pem) {
        Ok(()) => tracing::info!("Published CSR for auto-approval at {}", path.display()),
        Err(e) => tracing::debug!("could not write {}: {e}", path.display()),
    }
}

/// Assemble the registration payload from the current configuration.
///
/// Registration is how a worker reports its configuration, and *all* of it can
/// have changed since the machine last booted -- or since the server last
/// delivered values -- so this is rebuilt from `cfg` every time rather than
/// cached.
pub fn register_request(cfg: &CoreConfig, csr_pem: String, kind: &str) -> RegisterRequest {
    RegisterRequest {
        protocols: PROTOCOLS,
        name: cfg.name.clone(),
        arches: cfg.arches.clone(),
        version: cfg.version.clone(),
        kind: kind.to_string(),
        csr_pem,
        enrollment_token: cfg.enrollment_token.clone(),
        embedded_secret: cfg.embedded_secret.clone(),
        affinity: cfg.tunables.packages.clone(),
        priority: cfg.tunables.priority,
        concurrency: u32::try_from(cfg.tunables.concurrency).unwrap_or(u32::MAX),
        settings: cfg.settings.declare(),
    }
}

/// The server has revoked this worker: the one enrollment failure that waiting
/// does not fix.
#[derive(Debug)]
pub struct Revoked;

impl std::fmt::Display for Revoked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this worker was revoked by the server; approve it again to resume")
    }
}

impl std::error::Error for Revoked {}

/// How long a worker refused for its protocol waits before registering again.
///
/// Slow, because only an upgrade on one side or the other changes the answer.
/// Not an exit, because systemd would only restart the worker into the same
/// refusal.
const REFUSED_RETRY: Duration = Duration::from_secs(300);

/// [`ensure_enrolled`], retried every poll interval until it succeeds.
///
/// The server may not be reachable yet -- still starting in the same compose
/// stack -- or may briefly go away, and a worker waits for it rather than
/// exiting. Except when it was revoked: that is returned, so the process exits
/// loudly for the operator instead of retrying forever. A server that speaks
/// no protocol this worker does is waited for too, but slowly, and said once.
pub async fn enroll(cfg: &CoreConfig, identity: &Identity, kind: &str) -> Result<WorkerClient> {
    let mut refused: Option<String> = None;
    loop {
        match ensure_enrolled(cfg, identity, kind).await {
            Ok(client) => return Ok(client),
            Err(e) if e.downcast_ref::<Revoked>().is_some() => return Err(e),
            Err(e) if e.downcast_ref::<Incompatible>().is_some() => {
                let message = format!("{e:#}");
                if refused.as_ref() != Some(&message) {
                    tracing::error!("{message}; trying again every {}s", REFUSED_RETRY.as_secs());
                    refused = Some(message);
                }
                tokio::time::sleep(REFUSED_RETRY).await;
            }
            Err(e) => {
                tracing::warn!(
                    "Enrollment not complete ({e:#}); retrying in {}s",
                    cfg.tunables.poll_interval.as_secs()
                );
                tokio::time::sleep(cfg.tunables.poll_interval).await;
            }
        }
    }
}

/// Ensure the worker is enrolled and return an authenticated mTLS client.
///
/// The worker registers on **every** startup, not only the first. Registration
/// carries its name, arches, concurrency, priority and package affinity — all of
/// which come from the environment and any of which may have been edited since
/// the last boot — so skipping it would let the server's picture of the fleet
/// drift from reality. Registration is idempotent: it is keyed on the stable
/// SPKI fingerprint of the persisted keypair, and it never alters approval
/// state, so a revoked worker that comes back stays revoked (it does refresh
/// `last_seen`, which is how the UI can show that the machine is asking again).
///
/// It is also where this worker and the server agree on a worker protocol, so
/// it has to succeed before any work, even with a signed certificate already
/// persisted: a worker upgraded while the server was down would otherwise go
/// on speaking whatever the server agreed with its previous binary. A failure
/// is returned, and [`enroll`] tries again. That costs nothing -- a worker that
/// cannot reach the server to register could not claim a job from it either --
/// and the bundled topology, which starts the worker and the server from one
/// `docker compose up`, sees a few retries instead of an unregistered start.
pub async fn ensure_enrolled(
    cfg: &CoreConfig,
    identity: &Identity,
    kind: &str,
) -> Result<WorkerClient> {
    tracing::info!("Worker fingerprint: {}", identity.fingerprint);

    let csr_pem = identity.generate_csr(&cfg.name)?;

    if identity.is_enrolled() {
        // Reuse the CA we already pinned rather than re-running trust-on-first-use.
        let ca_pem = identity.ca_pem()?;
        let request = register_request(cfg, csr_pem.clone(), kind);
        let client = WorkerClient::enrollment(&cfg.aurcache_url, &ca_pem)?;
        let status = match client.register(&request).await {
            Ok(status) => status,
            Err(e) if e.downcast_ref::<Incompatible>().is_some() => return Err(e),
            Err(e) => {
                // A rotated CA looks exactly like this: the pinned CA cannot
                // verify the server's new certificate, so the connection fails
                // before anything else can run.
                if let Some(client) =
                    recover_from_rotated_ca(cfg, identity, &csr_pem, kind, &e).await?
                {
                    return Ok(client);
                }
                return Err(e.context("registering"));
            }
        };
        tracing::info!(
            "Registered (status: {}, worker protocol {}, lease {}s, heartbeat every {}s)",
            status.status,
            status.protocol,
            status.lease_ttl_secs,
            status.heartbeat_interval_secs,
        );
        // Revocation is terminal, like on the fresh path below: a revoked
        // worker that carried on would run forever failing every claim,
        // instead of exiting loudly for the operator.
        if status.status == ApprovalStatus::Revoked {
            return Err(Revoked.into());
        }
        // Adopt a certificate the server has re-issued instead of discarding
        // it. The server re-issues when the one it had on file was signed by a
        // CA it no longer has, and a worker that ignored the replacement kept
        // presenting a certificate nothing could verify.
        if let Some(client) = try_finish_enrollment(cfg, identity, &status, &request)? {
            return Ok(client);
        }

        // Approved or not: the section describes the deployment, and a worker
        // approved later in this process builds with what this client holds.
        tracing::info!("Reusing persisted worker certificate");
        let client = WorkerClient::authenticated(
            &cfg.aurcache_url,
            &ClientIdentity {
                ca_pem: &ca_pem,
                cert_pem: &identity.cert_pem()?,
                key_pem: &identity.key_pem(),
            },
            request,
            Lease::of(&status),
            repo_section(cfg, &status),
        )?;
        return Ok(client);
    }

    // 1. Pin the server CA (verified against a configured fingerprint or TOFU).
    let ca_pem = fetch_and_pin_ca(&cfg.aurcache_url, cfg.server_ca_fingerprint.as_deref())
        .await
        .context("pinning server CA")?;

    let enroll_client = WorkerClient::enrollment(&cfg.aurcache_url, &ca_pem)?;

    // 2. Submit our CSR and publish it for co-located auto-approval.
    publish_csr_to_enrollment_dir(cfg, &identity.fingerprint, &csr_pem);

    let request = register_request(cfg, csr_pem, kind);
    let mut status = enroll_client
        .register(&request)
        .await
        .context("registering")?;

    // 3. Poll until approved.
    loop {
        if let Some(client) = try_finish_enrollment(cfg, identity, &status, &request)? {
            tracing::info!("Worker approved and enrolled");
            return Ok(client);
        }
        if status.status == ApprovalStatus::Revoked {
            return Err(Revoked.into());
        }
        tracing::info!("Awaiting approval (status: {})…", status.status);
        tokio::time::sleep(cfg.tunables.poll_interval).await;
        status = enroll_client
            .register_status(&identity.fingerprint)
            .await
            .context("polling enrollment status")?;
    }
}

/// Re-pin the server's CA and enrol again, when the pinned one has stopped
/// working because the server's CA was regenerated.
///
/// Only attempted when `AURCACHE_SERVER_CA_FINGERPRINT` is configured, and the
/// newly fetched CA is checked against it. That is the whole reason this is
/// safe to do automatically: re-pinning on a failed connection is otherwise
/// indistinguishable from accepting whatever an attacker offers, which is
/// precisely what pinning exists to prevent.
///
/// Without a configured fingerprint the situation is reported rather than
/// papered over, because only the operator can tell a legitimate rotation from
/// an interception.
///
/// Returns `None` when recovery was not attempted or did not apply, leaving the
/// caller to register again later -- a server that is merely not listening yet
/// must not cost a worker its enrolment.
async fn recover_from_rotated_ca(
    cfg: &CoreConfig,
    identity: &Identity,
    csr_pem: &str,
    kind: &str,
    cause: &anyhow::Error,
) -> Result<Option<WorkerClient>> {
    let Some(expected) = cfg.server_ca_fingerprint.as_deref() else {
        // Once per process: registering is retried every poll interval, and
        // most failures are a server that is merely down, which this advice
        // would otherwise follow every time.
        static ADVISED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !ADVISED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                "Registering failed ({cause:#}). If the server's CA was regenerated \
                 this worker cannot tell that apart from an interception, so it will keep \
                 trying with the CA it pinned. Set AURCACHE_SERVER_CA_FINGERPRINT to let it \
                 recover on its own, or remove the pinned CA to enrol afresh."
            );
        }
        return Ok(None);
    };

    let Ok(fresh_ca) = fetch_and_pin_ca(&cfg.aurcache_url, Some(expected)).await else {
        // Unreachable, or offering a CA that fails the fingerprint check. Either
        // way this is not a rotation we can act on.
        return Ok(None);
    };

    if identity.ca_pem().is_ok_and(|pinned| pinned == fresh_ca) {
        // Same CA as before, so the failure was something else -- the server
        // starting up, most likely.
        return Ok(None);
    }

    tracing::warn!(
        "The server's CA has changed and matches the configured fingerprint; \
         re-enrolling with the new one"
    );
    let client = WorkerClient::enrollment(&cfg.aurcache_url, &fresh_ca)?;
    publish_csr_to_enrollment_dir(cfg, &identity.fingerprint, csr_pem);
    let request = register_request(cfg, csr_pem.to_string(), kind);
    let status = client
        .register(&request)
        .await
        .context("re-registering after the server CA changed")?;
    try_finish_enrollment(cfg, identity, &status, &request)
}

/// If the status carries a signed certificate, persist it and build the
/// authenticated client, which sends `request` again whenever the server asks
/// this worker to register. Returns `None` while still pending.
fn try_finish_enrollment(
    cfg: &CoreConfig,
    identity: &Identity,
    status: &RegisterStatus,
    request: &RegisterRequest,
) -> Result<Option<WorkerClient>> {
    let (Some(cert), Some(ca)) = (&status.signed_cert, &status.ca_cert) else {
        return Ok(None);
    };
    identity.store_signed(cert, ca)?;
    let client = WorkerClient::authenticated(
        &cfg.aurcache_url,
        &ClientIdentity {
            ca_pem: ca,
            cert_pem: cert,
            key_pem: &identity.key_pem(),
        },
        request.clone(),
        Lease::of(status),
        repo_section(cfg, status),
    )?;
    Ok(Some(client))
}

/// The `[repo]` section for this worker, rendered from the server's template
/// with the host it actually reaches the server on.
///
/// From any answer to a registration, approved or still pending: it
/// describes the deployment rather than this worker's standing.
fn repo_section(cfg: &CoreConfig, status: &RegisterStatus) -> Option<RepoSection> {
    let section = template(status).and_then(|template| {
        RepoSection::render(
            template,
            &cfg.aurcache_url,
            cfg.repo_host.as_deref(),
            cfg.repo_url.as_deref(),
        )
    });
    match server(status, section.as_ref()) {
        Ok(server) => tracing::info!("Package repository for this worker: {server}"),
        Err(no_repo) => tracing::warn!("{no_repo}"),
    }
    section
}

/// The server's `[repo]` template, when it sent one that is not blank.
fn template(status: &RegisterStatus) -> Option<&str> {
    status
        .repo_template
        .as_deref()
        .filter(|template| !template.trim().is_empty())
}

/// Where `section`, rendered from `status`'s template, points builds.
fn server<'a>(
    status: &RegisterStatus,
    section: Option<&'a RepoSection>,
) -> Result<&'a url::Url, NoRepo> {
    if template(status).is_none() {
        return Err(NoRepo::NoTemplate);
    }
    section
        .and_then(RepoSection::server)
        .ok_or(NoRepo::Unusable)
}

/// Why this worker has no package repository to give its builds.
/// Shown, it says what to do about it.
#[derive(Debug, PartialEq, Eq)]
enum NoRepo {
    /// The server sent no template. `AURCACHE_REPO_URL` changes a template,
    /// so it cannot stand in for one.
    NoTemplate,
    /// The template gave no section with a URL that the worker can fetch.
    Unusable,
}

impl std::fmt::Display for NoRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoTemplate => {
                "The server sent no package repository template, so builds cannot resolve \
                 AURCache-built dependencies. Every AURCache server sends one: check that \
                 AURCACHE_URL names an AURCache server"
            }
            Self::Unusable => {
                "No usable [repo] section for this worker; builds cannot resolve \
                 AURCache-built dependencies. Set AURCACHE_REPO_URL on this worker to the \
                 package repository's base URL as it reaches it, such as http://aurcache:8081"
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(status: ApprovalStatus) -> RegisterStatus {
        RegisterStatus {
            status,
            signed_cert: None,
            ca_cert: None,
            repo_template: Some(
                "[repo]\nSigLevel = Never\nServer = http://%AURCACHE_HOST%:8081/$arch\n".into(),
            ),
            protocol: 1,
            lease_ttl_secs: 60,
            heartbeat_interval_secs: 15,
        }
    }

    /// A worker holding a certificate whose registration is still pending
    /// builds its client from that answer; if it is approved later in the
    /// same process, its builds still need the section.
    #[test]
    fn a_pending_answer_still_gives_the_section() {
        let cfg = CoreConfig {
            aurcache_url: "https://aurcache:8083".into(),
            ..CoreConfig::from_env("test".into(), Vec::new())
        };
        let section = repo_section(&cfg, &status(ApprovalStatus::Pending)).expect("a section");
        assert_eq!(
            section.db_url("x86_64").as_deref(),
            Some("http://aurcache:8081/x86_64/repo.db")
        );
    }

    /// A server that publishes no repository sends no template.
    #[test]
    fn no_template_is_no_section() {
        let cfg = CoreConfig::from_env("test".into(), Vec::new());
        let none = RegisterStatus {
            repo_template: None,
            ..status(ApprovalStatus::Approved)
        };
        assert_eq!(repo_section(&cfg, &none), None);
        let warning = server(&none, None).unwrap_err();
        assert_eq!(warning, NoRepo::NoTemplate);
        let warning = warning.to_string();
        assert!(
            warning.starts_with("The server sent no package repository template"),
            "{warning}"
        );
        assert!(!warning.contains("AURCACHE_REPO_URL"), "{warning}");

        let blank = RegisterStatus {
            repo_template: Some("\n".into()),
            ..status(ApprovalStatus::Approved)
        };
        assert_eq!(repo_section(&cfg, &blank), None);
        assert_eq!(server(&blank, None), Err(NoRepo::NoTemplate));
    }

    /// A template that gives no URL to fetch from is fixed on the worker,
    /// with `AURCACHE_REPO_URL`.
    #[test]
    fn an_unusable_template_names_the_override() {
        let cfg = CoreConfig {
            aurcache_url: "not a URL".into(),
            ..CoreConfig::from_env("test".into(), Vec::new())
        };
        let approved = status(ApprovalStatus::Approved);
        let section = repo_section(&cfg, &approved);
        let warning = server(&approved, section.as_ref()).unwrap_err();
        assert_eq!(warning, NoRepo::Unusable);
        assert!(
            warning
                .to_string()
                .contains("Set AURCACHE_REPO_URL on this worker"),
            "{warning}"
        );

        let cfg = CoreConfig {
            repo_url: Some("http://aurcache:8081".into()),
            ..cfg
        };
        let section = repo_section(&cfg, &approved);
        assert_eq!(
            server(&approved, section.as_ref()).map(url::Url::as_str),
            Ok("http://aurcache:8081/$arch")
        );
    }
}
