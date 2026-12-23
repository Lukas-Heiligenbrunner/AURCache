//! Whether a package's git repository is on the local network, as the server
//! sees it. With `build_local_network` at `auto`, that is what lets the
//! package's builds reach the local network: such a package is the
//! operator's own. See design/implemented/build-local-network.md.

use aurcache_common::settings::LocalNetworkMode;
use aurcache_common::source::{Transport, transport};
use aurcache_common::worker::LocalNetwork;
use aurcache_db::packages::{self, SourceData, SourceHost};
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};
use std::time::Duration;

/// How long a job waits for its package's host to resolve, when no version
/// check has decided yet. The claim is already committed, and the worker
/// waits for the job.
const CLAIM_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Where a repository is, from its URL alone.
#[derive(Debug, PartialEq, Eq)]
enum Location {
    /// A `file://` URL or a local path: on the server itself.
    Server,
    /// A host name or an address, as the URL writes it.
    Host(String),
}

/// Where the repository at `url` is; `None` for a URL that the server does
/// not fetch.
fn location(url: &str) -> Option<Location> {
    match transport(url)? {
        Transport::Ssh(remote) => Some(Location::Host(remote.host)),
        Transport::Other if url.starts_with("file://") || !url.contains("://") => {
            Some(Location::Server)
        }
        Transport::Other => {
            let host = match url::Url::parse(url).ok()?.host()? {
                url::Host::Domain(name) => name.to_string(),
                url::Host::Ipv4(addr) => addr.to_string(),
                url::Host::Ipv6(addr) => addr.to_string(),
            };
            Some(Location::Host(host))
        }
    }
}

/// Carrier-grade NAT's shared range, `100.64.0.0/10`, which Tailscale
/// addresses its hosts in.
fn is_shared(addr: Ipv4Addr) -> bool {
    let [first, second, ..] = addr.octets();
    first == 100 && (second & 0xc0) == 64
}

fn is_local_v4(addr: Ipv4Addr) -> bool {
    addr.is_loopback() || addr.is_private() || addr.is_link_local() || is_shared(addr)
}

/// Whether `addr` is in a local range: loopback, private, link-local, the
/// shared range, a unique local IPv6 address, or the IPv4-mapped form of
/// one of these. A global IPv6 address is not, though it may be on the LAN.
fn is_local(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => is_local_v4(addr),
        IpAddr::V6(addr) => {
            addr.is_loopback()
                || addr.is_unique_local()
                || addr.is_unicast_link_local()
                || addr.to_ipv4_mapped().is_some_and(is_local_v4)
        }
    }
}

/// `addr` as IPv4, when it is one or the IPv4-mapped form of one.
fn as_v4(addr: IpAddr) -> Option<Ipv4Addr> {
    match addr {
        IpAddr::V4(addr) => Some(addr),
        IpAddr::V6(addr) => addr.to_ipv4_mapped(),
    }
}

fn is_loopback(addr: IpAddr) -> bool {
    addr.is_loopback() || as_v4(addr).is_some_and(|addr| addr.is_loopback())
}

/// Where a host with the addresses `addrs` is; `None` for no address.
///
/// Remote with a public IPv4 address, whatever its local ones: the host may
/// be reached through it. Otherwise local with a local address other than
/// loopback, or when every address is loopback (a git server on the server's
/// own host). A global IPv6 address is no evidence: a LAN host often has one.
fn classify(addrs: &[IpAddr]) -> Option<SourceHost> {
    if addrs.is_empty() {
        return None;
    }
    let is_public_v4 = |addr: &IpAddr| as_v4(*addr).is_some_and(|addr| !is_local_v4(addr));
    if addrs.iter().any(is_public_v4) {
        return Some(SourceHost::Remote);
    }
    let is_lan = |addr: &IpAddr| is_local(*addr) && !is_loopback(*addr);
    let is_this_host = addrs.iter().all(|addr| is_loopback(*addr));
    Some(if is_this_host || addrs.iter().any(is_lan) {
        SourceHost::Local
    } else {
        SourceHost::Remote
    })
}

/// [`decide`], blocking on DNS.
fn resolve(source: &SourceData) -> Option<SourceHost> {
    let SourceData::Git { spec } = source else {
        return None;
    };
    let host = match location(&spec.url)? {
        Location::Server => return Some(SourceHost::Local),
        Location::Host(host) => host,
    };
    let addrs = match (host.as_str(), 0).to_socket_addrs() {
        Ok(addrs) => addrs,
        Err(e) => {
            tracing::debug!("could not resolve {host}, the host of a git source: {e}");
            return None;
        }
    };
    let addrs: Vec<IpAddr> = addrs.map(|addr| addr.ip()).collect();
    classify(&addrs)
}

/// Where the git repository of a package from `source` is, resolving its
/// host off the async executor.
///
/// `None` for a source that is not git, a URL that the server does not
/// fetch, and a host that does not resolve now.
pub async fn decide(source: &SourceData) -> Option<SourceHost> {
    if !matches!(source, SourceData::Git { .. }) {
        return None;
    }
    let source = source.clone();
    tokio::task::spawn_blocking(move || resolve(&source))
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("the task resolving a git source's host died: {e}");
            None
        })
}

/// `lookup`'s answer, or `None` once `timeout` has passed.
async fn within(
    lookup: impl Future<Output = Option<SourceHost>>,
    timeout: Duration,
) -> Option<SourceHost> {
    tokio::time::timeout(timeout, lookup)
        .await
        .unwrap_or_else(|_| {
            tracing::warn!(
                "a git source's host did not resolve within {timeout:?}; its build may not \
                 reach the local network"
            );
            None
        })
}

/// Whether `pkg`'s builds may reach the local network, its
/// `build_local_network` setting being `mode`.
///
/// For `auto`, a git package's recorded answer, or one resolved now for a
/// package that has none yet, within a few seconds, which is not stored: the
/// version check stores it. A host that does not resolve in time reads as
/// remote.
pub async fn access(mode: LocalNetworkMode, pkg: &packages::Model) -> LocalNetwork {
    let host = match mode {
        LocalNetworkMode::On => return LocalNetwork::Reachable,
        LocalNetworkMode::Off => return LocalNetwork::Refused,
        LocalNetworkMode::Auto => match (&pkg.source_data, pkg.source_host) {
            (SourceData::Git { .. }, Some(host)) => Some(host),
            (SourceData::Git { .. }, None) => {
                within(decide(&pkg.source_data), CLAIM_LOOKUP_TIMEOUT).await
            }
            (SourceData::Aur { .. } | SourceData::Upload { .. }, _) => None,
        },
    };
    match host {
        Some(SourceHost::Local) => LocalNetwork::Reachable,
        Some(SourceHost::Remote) | None => LocalNetwork::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::{Location, access, classify, is_local, location, resolve, within};
    use aurcache_common::settings::LocalNetworkMode;
    use aurcache_common::worker::LocalNetwork;
    use aurcache_db::packages::{GitSourceSpec, SourceData, SourceHost};
    use aurcache_db::testing::{memory_db, package};
    use sea_orm::ActiveValue::Set;
    use std::net::IpAddr;
    use std::time::Duration;

    fn git(url: &str) -> SourceData {
        SourceData::Git {
            spec: GitSourceSpec {
                url: url.to_string(),
                r#ref: "main".to_string(),
                subfolder: String::new(),
            },
        }
    }

    #[test]
    fn a_repository_is_located_by_its_url() {
        let host = |name: &str| Some(Location::Host(name.to_string()));
        for (url, expected) in [
            ("https://gitea.lan/me/hello.git", host("gitea.lan")),
            (
                "http://user:pass@10.0.0.5:3000/me/hello.git",
                host("10.0.0.5"),
            ),
            ("https://[fd00::5]:3000/me/hello.git", host("fd00::5")),
            ("git://git.lan/hello.git", host("git.lan")),
            (
                "ssh://git@192.168.1.5:2222/me/hello.git",
                host("192.168.1.5"),
            ),
            ("git@gitea.lan:me/hello.git", host("gitea.lan")),
            ("file:///srv/git/hello.git", Some(Location::Server)),
            ("/srv/git/hello.git", Some(Location::Server)),
            ("host:repo.git", None),
        ] {
            assert_eq!(location(url), expected, "{url}");
        }
    }

    #[test]
    fn local_ranges_are_those_of_a_lan() {
        for addr in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.5",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fd00::5",
            "fe80::1",
            "::ffff:192.168.1.5",
        ] {
            assert!(is_local(addr.parse::<IpAddr>().unwrap()), "{addr}");
        }
        for addr in [
            "1.1.1.1",
            "100.128.0.1",
            "172.32.0.1",
            "2001:db8::1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(!is_local(addr.parse::<IpAddr>().unwrap()), "{addr}");
        }
    }

    /// A public IPv4 address makes a host remote, whatever else it has. A
    /// global IPv6 address does not, and loopback beside other addresses
    /// says nothing.
    #[test]
    fn a_host_is_local_by_its_lan_addresses() {
        let addrs = |list: &[&str]| -> Vec<IpAddr> {
            list.iter().map(|addr| addr.parse().unwrap()).collect()
        };
        for (list, expected) in [
            (&["192.168.1.5"][..], Some(SourceHost::Local)),
            (&["192.168.1.5", "fd00::5"][..], Some(SourceHost::Local)),
            (&["192.168.1.5", "2001:db8::5"][..], Some(SourceHost::Local)),
            (&["127.0.0.1"][..], Some(SourceHost::Local)),
            (&["127.0.0.1", "::1"][..], Some(SourceHost::Local)),
            (&["203.0.113.7"][..], Some(SourceHost::Remote)),
            (&["203.0.113.7", "127.0.0.1"][..], Some(SourceHost::Remote)),
            (&["10.0.0.5", "203.0.113.7"][..], Some(SourceHost::Remote)),
            (
                &["10.0.0.5", "::ffff:203.0.113.7"][..],
                Some(SourceHost::Remote),
            ),
            (&["2001:db8::5"][..], Some(SourceHost::Remote)),
            (&["::1", "2001:db8::5"][..], Some(SourceHost::Remote)),
            (&[][..], None),
        ] {
            assert_eq!(classify(&addrs(list)), expected, "{list:?}");
        }
    }

    /// A lookup that does not answer in time gives no answer, which reads as
    /// remote.
    #[tokio::test]
    async fn a_slow_lookup_gives_no_answer() {
        let lookup = std::future::pending();
        assert_eq!(within(lookup, Duration::from_millis(10)).await, None);
        let answered = async { Some(SourceHost::Local) };
        assert_eq!(
            within(answered, Duration::from_secs(1)).await,
            Some(SourceHost::Local)
        );
    }

    /// Only literals and `localhost`, which resolve without a DNS server.
    #[test]
    fn a_git_repository_is_local_by_where_its_host_is() {
        for (url, expected) in [
            ("https://192.168.1.5/me/hello.git", Some(SourceHost::Local)),
            (
                "https://[fd00::5]:3000/me/hello.git",
                Some(SourceHost::Local),
            ),
            ("ssh://git@10.0.0.5/me/hello.git", Some(SourceHost::Local)),
            (
                "http://localhost:3000/me/hello.git",
                Some(SourceHost::Local),
            ),
            ("https://203.0.113.7/me/hello.git", Some(SourceHost::Remote)),
            (
                "https://[2001:db8::7]/me/hello.git",
                Some(SourceHost::Remote),
            ),
            ("file:///srv/git/hello.git", Some(SourceHost::Local)),
            ("/srv/git/hello.git", Some(SourceHost::Local)),
        ] {
            assert_eq!(resolve(&git(url)), expected, "{url}");
        }
        let aur = SourceData::Aur {
            name: "hello".to_string(),
        };
        assert_eq!(resolve(&aur), None);
    }

    /// `auto` follows the source: an AUR package never reaches the local
    /// network, a git package does when its repository is local, from the
    /// recorded answer, or one resolved now without it. `on` and `off` decide
    /// alone.
    #[tokio::test]
    async fn auto_follows_where_the_source_is() {
        let db = memory_db().await;
        let aur = package("hello").insert(&db).await;
        let local = package("mine")
            .source(git("https://192.168.1.5/me/mine.git"))
            .insert(&db)
            .await;
        let public = package("theirs")
            .source(git("https://203.0.113.7/them/theirs.git"))
            .insert(&db)
            .await;
        // A recorded answer is not resolved again.
        let recorded = package("recorded")
            .source(git("https://203.0.113.7/them/recorded.git"))
            .with(|row| row.source_host = Set(Some(SourceHost::Local)))
            .insert(&db)
            .await;

        for (pkg, expected) in [
            (&aur, LocalNetwork::Refused),
            (&local, LocalNetwork::Reachable),
            (&public, LocalNetwork::Refused),
            (&recorded, LocalNetwork::Reachable),
        ] {
            assert_eq!(
                access(LocalNetworkMode::Auto, pkg).await,
                expected,
                "{}",
                pkg.name
            );
        }
        assert_eq!(
            access(LocalNetworkMode::On, &aur).await,
            LocalNetwork::Reachable
        );
        assert_eq!(
            access(LocalNetworkMode::Off, &local).await,
            LocalNetwork::Refused
        );
    }
}
