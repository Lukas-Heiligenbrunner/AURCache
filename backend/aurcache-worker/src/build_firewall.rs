//! What a build may connect to. The design, with the reasons for each rule,
//! is design/implemented/build-network.md.
//!
//! Builds share the worker's network namespace and run code from people other
//! than the operator, as the build user and as root in the build's container.
//! That code must stay off the worker's local network and the server, whose
//! worker protocol takes a rogue registration and whose API, without OAuth,
//! serves anyone.
//!
//! ## The policy
//!
//! For every connection a build makes, in this order:
//!
//! 1. established and related traffic: accepted;
//! 2. DNS to the resolvers that a build can be given ([`build_resolvers`]):
//!    accepted;
//! 3. the allowlist, exact `host:port` pairs (the `Server =` lines of the
//!    build's `pacman.conf`, `WORKER_BUILD_ALLOW`): accepted;
//! 4. local destinations ([`local`]: fixed ranges and the worker's links),
//!    every address of the worker host, and every address of the server's
//!    hosts: refused, except a listener of the same build. A build that may
//!    reach the local network is refused only loopback and the worker
//!    protocol's endpoints there;
//! 5. everything else: accepted.
//!
//! Names are resolved, and the host's links read, as each build starts. The
//! server's hosts are resolved, and the links read, at startup too, which
//! must succeed for the policy to be in place, and builds only add to what
//! they make local, so a failed lookup never reopens anything. Refusals are a
//! reset or an ICMP error, recorded for the build's log.
//!
//! ## Which processes are a build's
//!
//! Each build has a cgroup of its own, which nspawn keeps its container in,
//! so `socket cgroupv2` matches every socket it opens, root's included, and
//! none of the worker's. The patched `makechrootpkg` rules out what a socket
//! match cannot see: raw frames, and sockets that the kernel opens for a
//! mount.
//!
//! Where the policy cannot be applied ([`Cause`]), builds run without it and
//! the worker says why and how to fix it, unless `WORKER_BUILD_FIREWALL` is
//! `required` ([`Mode`]): then the worker takes no builds.
//!
//! ## Layout
//!
//! Each worker owns one table ([`Table`]), made afresh at startup with the
//! baseline (rules 1, 4 and 5), the local sets, and a chain that each build's
//! own rules (2 to 4) hook into. Those load in one transaction after the
//! build's cgroup exists and before it starts, and go when it ends.
//!
//! A build's packet to a local address carries a mark naming the build, and
//! the input hook accepts it only into a socket of the same build: its own
//! listeners. Marks are build ids, so workers of different servers need
//! network namespaces of their own.
//!
//! `WORKER_BUILD_FIREWALL=0` installs none of this, and removes the table, as
//! a worker that falls back to builds without the policy does.

mod fallback;
mod local;

pub use fallback::{Cause, FIX_LINK, MODE_ENV, Mode, RETRY_EVERY, UnknownMode};

use anyhow::{Context, Result};
use aurcache_common::worker::LocalNetwork;
use aurcache_worker_core::repo::Endpoint;
use ipnet::IpNet;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::cgroup::{BuildCgroup, CgroupName, Hierarchy};

/// A build's packet to a local address carries a mark ([`Table::mark`]). This
/// is its top byte, and the rest names the build. Only those packets are
/// marked, and only while they cross loopback.
const MARK_TAG: u32 = 0x4100_0000;
const MARK_MASK: u32 = 0xff00_0000;

/// How many refused destinations a build records. Past that, refusals still
/// happen; they are only no longer listed.
const REFUSALS_RECORDED: u32 = 1024;

/// The nftables table one worker owns.
///
/// Named after the worker, so that workers sharing a network namespace each
/// make, fill and remove only their own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    name: String,
}

impl Table {
    /// The table of the worker known by `id`, its identity's fingerprint:
    /// `aurcache_worker_` and the first 16 hex digits of it.
    #[must_use]
    pub fn for_worker(id: &str) -> Self {
        let id: String = id
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(16)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        Self {
            name: format!("aurcache_worker_{id}"),
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The mark carried by a build's packets to a local address: the tag, and
    /// the build's id below it.
    #[must_use]
    pub const fn mark(&self, build_id: i32) -> u32 {
        #[allow(clippy::cast_sign_loss)]
        let id = build_id as u32;
        MARK_TAG | (id & !MARK_MASK)
    }
}

impl std::fmt::Display for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

/// An address family, as the rules handle each one apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    pub const ALL: [Self; 2] = [Self::V4, Self::V6];

    #[must_use]
    pub const fn of(addr: &IpAddr) -> Self {
        match addr {
            IpAddr::V4(_) => Self::V4,
            IpAddr::V6(_) => Self::V6,
        }
    }

    /// What nftables matches its header with: `ip` or `ip6`.
    const fn keyword(self) -> &'static str {
        match self {
            Self::V4 => "ip",
            Self::V6 => "ip6",
        }
    }

    /// Its name for `meta nfproto`.
    const fn nfproto(self) -> &'static str {
        match self {
            Self::V4 => "ipv4",
            Self::V6 => "ipv6",
        }
    }

    /// nftables' type for one of its addresses.
    const fn addr_type(self) -> &'static str {
        match self {
            Self::V4 => "ipv4_addr",
            Self::V6 => "ipv6_addr",
        }
    }

    /// The table's set of local destinations: the prefixes of the host's links
    /// and the addresses of the server's hosts.
    const fn local_set(self) -> &'static str {
        match self {
            Self::V4 => "local4",
            Self::V6 => "local6",
        }
    }

    /// Its loopback range.
    const fn loopback(self) -> &'static str {
        match self {
            Self::V4 => "127.0.0.0/8",
            Self::V6 => "::1",
        }
    }
}

/// `a, b, c`, for an nftables set.
fn joined<T: std::fmt::Display>(items: impl IntoIterator<Item = T>) -> String {
    items
        .into_iter()
        .map(|item| item.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What matches every socket of the processes in `cgroup` and the cgroups
/// below it.
fn matching(cgroup: &CgroupName) -> String {
    format!("socket cgroupv2 level {} \"{}\"", cgroup.level, cgroup.path)
}

/// What one build may and may not reach, every name resolved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// The DNS resolvers that a build can be given.
    pub resolvers: Vec<IpAddr>,
    /// The allowlist.
    pub allowed: Vec<SocketAddr>,
    /// The endpoints that the worker dials for the worker protocol: every
    /// address of its host, at its port.
    pub protocol: Vec<SocketAddr>,
    /// Whether the build may reach the local network: every destination but
    /// loopback and the worker protocol.
    pub local_network: LocalNetwork,
}

/// The table, made afresh: the baseline every build gets, on the builds'
/// cgroup, and the local sets, empty. They merge what is added to them, which
/// may overlap what they hold.
#[must_use]
pub fn baseline_script(table: &Table, builds: &CgroupName) -> String {
    let builds = matching(builds);
    let mut sets = String::new();
    let mut refusals = String::new();
    for family in Family::ALL {
        let set = family.local_set();
        let _ = writeln!(
            sets,
            "\tset {set} {{\n\t\ttype {}; flags interval; auto-merge;\n\t}}",
            family.addr_type()
        );
        let ip = family.keyword();
        let _ = writeln!(
            refusals,
            "\t\t{ip} daddr {{ {} }} goto refuse\n\t\t{ip} daddr @{set} goto refuse",
            joined(local::fixed(family))
        );
    }
    format!(
        "add table inet {table}\n\
         delete table inet {table}\n\
         table inet {table} {{\n\
         {sets}\
         \tchain output {{\n\
         \t\ttype filter hook output priority filter; policy accept;\n\
         \t\t{builds} jump builds\n\
         \t}}\n\
         \tchain builds {{\n\
         \t\tct state established,related accept\n\
         \t\tjump each_build\n\
         \t\tfib daddr type local goto refuse\n\
         {refusals}\
         \t}}\n\
         \tchain each_build {{\n\
         \t}}\n\
         \tchain refuse {{\n\
         \t\tmeta l4proto tcp reject with tcp reset\n\
         \t\treject with icmpx admin-prohibited\n\
         \t}}\n\
         \tchain input {{\n\
         \t\ttype filter hook input priority filter; policy accept;\n\
         \t\tiif \"lo\" meta mark & {MARK_MASK:#010x} == {MARK_TAG:#010x} jump each_build_in\n\
         \t}}\n\
         \tchain each_build_in {{\n\
         \t}}\n\
         }}\n"
    )
}

/// Add the host's `links` and the `server`'s addresses to the local sets,
/// which every build shares. They are only added to, so a short reading never
/// reopens anything. Past the repository's own `address:port`, which the
/// allowlist passes first, every port of the server's hosts is refused.
fn local_script(table: &Table, links: &[IpNet], server: &[IpAddr]) -> String {
    let mut s = String::new();
    for family in Family::ALL {
        let set = family.local_set();
        let mut local: Vec<IpNet> = links
            .iter()
            .copied()
            .chain(server.iter().copied().map(IpNet::from))
            .filter(|net| Family::of(&net.addr()) == family)
            .collect();
        local.sort_unstable();
        local.dedup();
        if !local.is_empty() {
            let _ = writeln!(s, "add element inet {table} {set} {{ {} }}", joined(local));
        }
    }
    s
}

/// The names of one build's chains and sets.
struct Names {
    /// Its chain, and the comment on every rule elsewhere that leads to it.
    chain: String,
    refuse: String,
    refused4: String,
    refused6: String,
}

impl Names {
    fn of(build_id: i32) -> Self {
        let chain = format!("build-{build_id}");
        Self {
            refuse: format!("{chain}-refuse"),
            refused4: format!("{chain}-refused4"),
            refused6: format!("{chain}-refused6"),
            chain,
        }
    }

    /// The set that records the build's refusals of `family`.
    fn refused(&self, family: Family) -> &str {
        match family {
            Family::V4 => &self.refused4,
            Family::V6 => &self.refused6,
        }
    }
}

/// One family's view of a policy.
struct FamilyPolicy {
    family: Family,
    resolvers: Vec<String>,
    /// `address . port`.
    allowed: Vec<String>,
    /// `address . port`.
    protocol: Vec<String>,
}

impl FamilyPolicy {
    fn of(policy: &Policy, family: Family) -> Self {
        Self {
            family,
            resolvers: policy
                .resolvers
                .iter()
                .filter(|a| Family::of(a) == family)
                .map(ToString::to_string)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            allowed: pairs(&policy.allowed, family),
            protocol: pairs(&policy.protocol, family),
        }
    }
}

/// `address . port` for each of one family's endpoints, deduplicated.
fn pairs(endpoints: &[SocketAddr], family: Family) -> Vec<String> {
    endpoints
        .iter()
        .filter(|a| Family::of(&a.ip()) == family)
        .map(|a| format!("{} . {}", a.ip(), a.port()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// One build's rules, loaded in one transaction, on the build's `cgroup`.
#[must_use]
pub fn build_script(table: &Table, build_id: i32, cgroup: &CgroupName, policy: &Policy) -> String {
    let n = Names::of(build_id);
    let mut s = String::new();
    let rule = |s: &mut String, chain: &str, body: &str| {
        let _ = writeln!(s, "add rule inet {table} {chain} {body}");
    };
    for family in Family::ALL {
        let _ = writeln!(
            s,
            "add set inet {table} {} {{ type {} . inet_proto . inet_service; \
             flags dynamic; size {REFUSALS_RECORDED}; }}",
            n.refused(family),
            family.addr_type()
        );
    }
    // A refusal is recorded in a rule of its own: a full set stops the rule
    // that adds to it, and the refusal must not stop with it.
    let _ = writeln!(s, "add chain inet {table} {}", n.refuse);
    for family in Family::ALL {
        rule(
            &mut s,
            &n.refuse,
            &format!(
                "meta nfproto {} meta l4proto {{ tcp, udp }} add @{} \
                 {{ ct original {} daddr . meta l4proto . ct original proto-dst }}",
                family.nfproto(),
                n.refused(family),
                family.keyword()
            ),
        );
    }
    rule(&mut s, &n.refuse, "goto refuse");

    let mark = table.mark(build_id);
    // Destinations are matched as the build asked for them, before any NAT:
    // Docker's embedded DNS answers 127.0.0.11:53 on another port, and a
    // port that Docker publishes on the host is rewritten to the container's
    // address.
    let _ = writeln!(s, "add chain inet {table} {}", n.chain);
    let views = Family::ALL.map(|family| FamilyPolicy::of(policy, family));
    for view in &views {
        let ip = view.family.keyword();
        if !view.resolvers.is_empty() {
            rule(
                &mut s,
                &n.chain,
                &format!(
                    "meta l4proto {{ tcp, udp }} ct original {ip} daddr {{ {} }} \
                     ct original proto-dst 53 accept",
                    view.resolvers.join(", ")
                ),
            );
        }
        if !view.allowed.is_empty() {
            rule(
                &mut s,
                &n.chain,
                &format!(
                    "meta l4proto {{ tcp, udp }} ct original {ip} daddr . ct original proto-dst \
                     {{ {} }} accept",
                    view.allowed.join(", ")
                ),
            );
        }
    }
    // With the local network, the worker host's addresses are reached like
    // any other address, so these go before the rule that marks them for the
    // input hook. A build never needs the worker protocol, whose registration
    // takes no client certificate. The allowlist comes first, so a worker
    // protocol on the repository's `address:port` stays reachable with it.
    // The worker protocol and loopback are matched before NAT and after it:
    // this chain runs after the output hook's DNAT, so `daddr` is the
    // translated destination.
    if policy.local_network == LocalNetwork::Reachable {
        for view in &views {
            let ip = view.family.keyword();
            if !view.protocol.is_empty() {
                let endpoints = view.protocol.join(", ");
                for destination in [
                    format!("ct original {ip} daddr . ct original proto-dst"),
                    format!("{ip} daddr . th dport"),
                ] {
                    rule(
                        &mut s,
                        &n.chain,
                        &format!(
                            "meta l4proto {{ tcp, udp }} {destination} {{ {endpoints} }} goto {}",
                            n.refuse
                        ),
                    );
                }
            }
            let loopback = view.family.loopback();
            rule(
                &mut s,
                &n.chain,
                &format!("ct original {ip} daddr != {loopback} {ip} daddr != {loopback} accept"),
            );
        }
    }
    let build = matching(cgroup);
    rule(
        &mut s,
        &n.chain,
        &format!("fib daddr type local meta mark set {mark:#010x} accept"),
    );
    for family in Family::ALL {
        let ip = family.keyword();
        rule(
            &mut s,
            &n.chain,
            &format!(
                "{ip} daddr {{ {} }} goto {}",
                joined(local::fixed(family)),
                n.refuse
            ),
        );
        rule(
            &mut s,
            &n.chain,
            &format!("{ip} daddr @{} goto {}", family.local_set(), n.refuse),
        );
    }
    rule(
        &mut s,
        "each_build_in",
        &format!(
            "meta mark {mark:#010x} {build} accept comment \"{}\"",
            n.chain
        ),
    );
    rule(
        &mut s,
        "each_build_in",
        &format!(
            "meta mark {mark:#010x} goto {} comment \"{}\"",
            n.refuse, n.chain
        ),
    );
    rule(
        &mut s,
        "each_build",
        &format!("{build} jump {} comment \"{}\"", n.chain, n.chain),
    );
    s
}

/// A rule that a build added to a shared chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleHandle {
    pub chain: String,
    pub handle: u64,
}

/// What a build's rules are in the table, read from its JSON listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Installed {
    /// Its rules in the shared chains.
    pub rules: Vec<RuleHandle>,
    /// Its own chains and sets, those present.
    pub chains: Vec<String>,
    pub sets: Vec<String>,
    /// The destinations it was refused.
    pub refused: Vec<Refusal>,
}

/// A destination a build was refused.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Refusal {
    pub addr: IpAddr,
    /// `tcp` or `udp`.
    pub protocol: String,
    pub port: u16,
    /// Whether it is an endpoint of the worker protocol, which no build
    /// reaches.
    pub is_worker_protocol: bool,
}

impl Refusal {
    /// Whether it was to loopback, which only the build's own listeners may
    /// use, local network or not.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        self.addr.is_loopback()
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{}",
            SocketAddr::new(self.addr, self.port),
            self.protocol
        )
    }
}

/// Find one build's rules, chains, sets and refusals in its table's listing,
/// `nft -j -a list table inet <table>`. `protocol` holds the worker
/// protocol's endpoints, which its refusals are told apart by.
#[must_use]
pub fn installed(listing: &serde_json::Value, build_id: i32, protocol: &[SocketAddr]) -> Installed {
    let n = Names::of(build_id);
    let mut found = Installed::default();
    let items = listing
        .get("nftables")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for item in items {
        if let Some(rule) = item.get("rule") {
            let comment = rule.get("comment").and_then(serde_json::Value::as_str);
            let chain = rule.get("chain").and_then(serde_json::Value::as_str);
            let handle = rule.get("handle").and_then(serde_json::Value::as_u64);
            if let (Some(c), Some(chain), Some(handle)) = (comment, chain, handle)
                && c == n.chain
            {
                found.rules.push(RuleHandle {
                    chain: chain.to_string(),
                    handle,
                });
            }
        } else if let Some(chain) = item.get("chain") {
            if let Some(name) = chain.get("name").and_then(serde_json::Value::as_str)
                && (name == n.chain || name == n.refuse)
            {
                found.chains.push(name.to_string());
            }
        } else if let Some(set) = item.get("set")
            && let Some(name) = set.get("name").and_then(serde_json::Value::as_str)
            && (name == n.refused4 || name == n.refused6)
        {
            found.sets.push(name.to_string());
            let elems = set
                .get("elem")
                .and_then(serde_json::Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            found
                .refused
                .extend(elems.iter().filter_map(|elem| refusal(elem, protocol)));
        }
    }
    // The build's own chain refers to the other, so it goes first.
    found.chains.sort_by_key(|c| c != &n.chain);
    found.refused.sort();
    found
}

/// One element of a refusal set: `{"concat": [addr, proto, port]}`, bare or
/// wrapped in `{"elem": {"val": ...}}`. `protocol` holds the worker
/// protocol's endpoints.
fn refusal(elem: &serde_json::Value, protocol: &[SocketAddr]) -> Option<Refusal> {
    let concat = elem
        .get("concat")
        .or_else(|| elem.get("elem")?.get("val")?.get("concat"))?
        .as_array()?;
    let [addr, l4, port] = concat.as_slice() else {
        return None;
    };
    let addr: IpAddr = addr.as_str()?.parse().ok()?;
    let port = u16::try_from(port.as_u64()?).ok()?;
    Some(Refusal {
        addr,
        protocol: l4.as_str()?.to_string(),
        port,
        is_worker_protocol: protocol.contains(&SocketAddr::new(addr, port)),
    })
}

/// Remove what [`installed`] found, in one transaction.
#[must_use]
pub fn removal_script(table: &Table, found: &Installed) -> String {
    let mut s = String::new();
    for rule in &found.rules {
        let _ = writeln!(
            s,
            "delete rule inet {table} {} handle {}",
            rule.chain, rule.handle
        );
    }
    for chain in &found.chains {
        let _ = writeln!(s, "flush chain inet {table} {chain}");
    }
    for chain in &found.chains {
        let _ = writeln!(s, "delete chain inet {table} {chain}");
    }
    for set in &found.sets {
        let _ = writeln!(s, "delete set inet {table} {set}");
    }
    s
}

/// The host's `resolv.conf`, which serves downloads outside the container, and
/// the container unless systemd-resolved listens on its stub.
const HOST_RESOLV_CONF: &str = "/etc/resolv.conf";

/// What nspawn gives the container as its `resolv.conf` while systemd-resolved
/// listens on its stub.
const STUB_RESOLV_CONF: &str = "/run/systemd/resolve/stub-resolv.conf";

/// The [`resolvers`] that a build can be given by `host` and by `stub`, which
/// exists only on a host with systemd-resolved.
fn build_resolvers(host: &Path, stub: &Path) -> Vec<IpAddr> {
    let mut found = resolvers(&std::fs::read_to_string(host).unwrap_or_default());
    if let Ok(stub) = std::fs::read_to_string(stub) {
        found.extend(resolvers(&stub));
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// The `nameserver` lines of a `resolv.conf`, a link-local address's zone
/// dropped. Without any, `127.0.0.1`, which libc then asks.
#[must_use]
pub fn resolvers(resolv_conf: &str) -> Vec<IpAddr> {
    let mut found: Vec<IpAddr> = resolv_conf
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == "nameserver").then_some(())?;
            let addr = words.next()?;
            addr.split('%').next()?.parse().ok()
        })
        .collect();
    if found.is_empty() {
        found.push(Ipv4Addr::LOCALHOST.into());
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// What a `pacman.conf` points pacman at: its `Server` and `CacheServer`
/// URLs, and the files it includes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mirrors {
    pub servers: Vec<Endpoint>,
    pub includes: Vec<String>,
}

/// Read [`Mirrors`] from a `pacman.conf` or a mirrorlist. A `file://` server
/// has no endpoint, and is left out.
#[must_use]
pub fn mirrors(conf: &str) -> Mirrors {
    let mut found = Mirrors::default();
    for line in conf.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Server" | "CacheServer" => {
                if let Some(endpoint) = url::Url::parse(value).ok().as_ref().and_then(|u| {
                    matches!(u.scheme(), "http" | "https")
                        .then(|| Endpoint::of(u))
                        .flatten()
                }) && !found.servers.contains(&endpoint)
                {
                    found.servers.push(endpoint);
                }
            }
            "Include" if !found.includes.iter().any(|i| i == value) => {
                found.includes.push(value.to_string());
            }
            _ => {}
        }
    }
    found
}

/// The server's hosts, refused to builds but for the repository's port.
#[derive(Clone, Debug, Default)]
pub struct ServerHosts {
    /// The repository, which builds are allowed.
    pub repo: Option<Endpoint>,
    /// Where the worker reaches the server's worker protocol.
    pub protocol: Option<Endpoint>,
}

/// What the server's hosts resolve to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ServerAddrs {
    /// Every address of its hosts, deduplicated.
    addrs: Vec<IpAddr>,
    /// The endpoints of the worker protocol.
    protocol: Vec<SocketAddr>,
}

/// What the server's hosts resolve to now. Blocking: DNS.
///
/// # Errors
/// When one does not resolve.
fn server_addrs(server: &ServerHosts) -> Result<ServerAddrs, Cause> {
    let resolve = |host: &Endpoint| {
        lookup(&host.host, host.port)
            .map_err(|e| Cause::ServerUnresolved(format!("{}: {e}", host.host)))
    };
    let mut found = ServerAddrs::default();
    if let Some(repo) = &server.repo {
        found
            .addrs
            .extend(resolve(repo)?.iter().map(SocketAddr::ip));
    }
    if let Some(protocol) = &server.protocol {
        found.protocol = resolve(protocol)?;
        found
            .addrs
            .extend(found.protocol.iter().map(SocketAddr::ip));
    }
    found.addrs.sort_unstable();
    found.addrs.dedup();
    Ok(found)
}

/// What a build's policy is made from, besides the server's hosts, before any
/// name is resolved.
#[derive(Clone)]
pub struct Inputs {
    /// Local destinations that every build on this worker may reach
    /// (`WORKER_BUILD_ALLOW`).
    pub allow: Vec<Endpoint>,
    /// The `pacman.conf` the build syncs and installs with.
    pub pacman_conf: PathBuf,
    /// The mirrorlist the server sent for the build, if any.
    pub mirrorlist: Option<String>,
    /// Whether the build may reach the local network, as its job says.
    pub local_network: LocalNetwork,
}

/// A policy resolved for one build, with what could not be.
struct Resolved {
    policy: Policy,
    /// The addresses that the server's hosts resolve to: the repository's, and
    /// the worker protocol's.
    server: Vec<IpAddr>,
    /// The prefixes of the host's links, as read for this build.
    links: Vec<IpNet>,
    /// Allowlist entries whose names did not resolve, already explained.
    skipped: Vec<String>,
}

/// Every address `host` resolves to, deduplicated.
fn lookup(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    let mut addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    addrs.sort_unstable();
    addrs.dedup();
    Ok(addrs)
}

/// `host:port`, an IPv6 address in brackets.
fn shown(endpoint: &Endpoint) -> String {
    if endpoint.host.contains(':') {
        format!("[{}]:{}", endpoint.host, endpoint.port)
    } else {
        format!("{}:{}", endpoint.host, endpoint.port)
    }
}

/// Resolve everything a build's policy names; a server's host that does not
/// resolve adds nothing. The worker protocol's endpoints are those resolved
/// now and the `known_protocol` ones, which startup resolved, so a failed
/// lookup never leaves it out. Blocking: DNS.
///
/// # Errors
/// When the build's `pacman.conf` cannot be read.
fn resolve(
    server: &ServerHosts,
    known_protocol: &[SocketAddr],
    inputs: &Inputs,
) -> Result<Resolved> {
    // The build's pacman.conf allows the repository itself.
    let found = |host: &Endpoint| lookup(&host.host, host.port).unwrap_or_default();
    let repo = server.repo.as_ref().map(found).unwrap_or_default();
    let mut protocol = server.protocol.as_ref().map(found).unwrap_or_default();
    protocol.extend_from_slice(known_protocol);
    protocol.sort_unstable();
    protocol.dedup();
    let mut server_addrs: Vec<IpAddr> = repo.iter().chain(&protocol).map(SocketAddr::ip).collect();
    server_addrs.sort_unstable();
    server_addrs.dedup();

    // What pacman is pointed at: the build's pacman.conf, what it includes
    // (read here: arch-nspawn gives the chroot the worker's own mirrors), and
    // the mirrorlist the server sent.
    let conf = std::fs::read_to_string(&inputs.pacman_conf)
        .with_context(|| format!("reading {}", inputs.pacman_conf.display()))?;
    let listed = mirrors(&conf);
    let mut servers = listed.servers;
    for include in &listed.includes {
        if let Ok(text) = std::fs::read_to_string(include) {
            servers.extend(mirrors(&text).servers);
        }
    }
    if let Some(list) = &inputs.mirrorlist {
        servers.extend(mirrors(list).servers);
    }
    let mut entries: Vec<Endpoint> = Vec::new();
    for server in servers.into_iter().chain(inputs.allow.iter().cloned()) {
        if !entries.contains(&server) {
            entries.push(server);
        }
    }

    let mut allowed = Vec::new();
    let mut skipped = Vec::new();
    for entry in entries {
        match lookup(&entry.host, entry.port) {
            Ok(addrs) => allowed.extend(addrs),
            Err(e) => skipped.push(format!("{}: {e}", shown(&entry))),
        }
    }
    allowed.sort_unstable();
    allowed.dedup();

    Ok(Resolved {
        policy: Policy {
            resolvers: build_resolvers(Path::new(HOST_RESOLV_CONF), Path::new(STUB_RESOLV_CONF)),
            allowed,
            protocol,
            local_network: inputs.local_network,
        },
        server: server_addrs,
        links: Vec::new(),
        skipped,
    })
}

/// Why `nft` did not do what it was asked. The text is what it, or `sudo`,
/// said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NftError {
    /// There is no `sudo` to run `nft` with.
    NoSudo(String),
    /// `nft` could not be run.
    Missing(String),
    /// It may not change the ruleset.
    Denied(String),
    /// `sudo` cannot become root: the kernel ignores its setuid bit, under
    /// no-new-privileges or on a filesystem mounted `nosuid`.
    SetuidIgnored(String),
    /// The kernel gives it no nftables: no `nf_tables`, or a netlink that
    /// qemu user-mode emulation does not carry.
    Unsupported(String),
    /// It refused the script, or failed some other way.
    Failed(String),
}

impl NftError {
    /// What a failed `sudo -n nft` printed on its standard error, sorted by
    /// what the operator can do about it. In English: [`nft`] runs both
    /// under `LC_ALL=C`.
    #[must_use]
    pub fn classify(stderr: &str) -> Self {
        // Sudo prints this in a container without `CAP_SYS_RESOURCE`, and
        // goes on: it says nothing about what failed.
        let stderr = stderr
            .lines()
            .filter(|line| !line.contains("setrlimit(RLIMIT_CORE)"))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        let said = |words: &[&str]| words.iter().any(|w| stderr.contains(w));
        if said(&["command not found"]) {
            Self::Missing(stderr)
        } else if said(&["\"no new privileges\" flag is set", "'nosuid' option"]) {
            Self::SetuidIgnored(stderr)
        } else if said(&[
            "a password is required",
            "is not allowed to",
            "Operation not permitted",
            "Permission denied",
        ]) {
            Self::Denied(stderr)
        } else if said(&[
            "Protocol not supported",
            "Address family not supported",
            "Function not implemented",
        ]) {
            Self::Unsupported(stderr)
        } else {
            Self::Failed(stderr)
        }
    }

    /// Whether `nft` reached nftables, where a table of this worker's can be.
    /// One that is missing, has no nftables or may not change the ruleset
    /// could not have made a table either.
    const fn reached_nftables(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

impl std::fmt::Display for NftError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSudo(e) => f.write_str(e),
            Self::Missing(e)
            | Self::Denied(e)
            | Self::SetuidIgnored(e)
            | Self::Unsupported(e)
            | Self::Failed(e) => write!(f, "nft: {e}"),
        }
    }
}

impl std::error::Error for NftError {}

/// Run `nft` as root, with `script` on its standard input when there is one.
fn nft(args: &[&str], script: Option<&str>) -> Result<String, NftError> {
    let io = |what: &str, e: std::io::Error| NftError::Failed(format!("{what}: {e}"));
    let mut child = Command::new("sudo")
        // English messages, which `NftError::classify` reads, from sudo and
        // from nft: sudo keeps an `LC_*` value without `/` or `%` for the
        // command it runs.
        .env("LC_ALL", "C")
        .arg("-n")
        .arg("nft")
        .args(args)
        .stdin(if script.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => NftError::NoSudo(format!("sudo: {e}")),
            _ => io("running sudo nft", e),
        })?;
    if let Some(script) = script
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin
            .write_all(script.as_bytes())
            .map_err(|e| io("writing to nft", e))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| io("waiting for nft", e))?;
    if !output.status.success() {
        return Err(NftError::classify(&String::from_utf8_lossy(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Held around every change to this worker's table, which only this process
/// writes: `nft` works a merge into the local sets out from its own copy of
/// them, so of two builds starting at once, the second would delete what the
/// first had already merged, and fail whole.
static LOAD: Mutex<()> = Mutex::new(());

fn load(script: &str) -> Result<(), NftError> {
    let _held = LOAD.lock().unwrap_or_else(PoisonError::into_inner);
    nft(&["-f", "-"], Some(script)).map(drop)
}

/// Remove this worker's table, if there is one.
fn remove_table(table: &Table) -> Result<(), NftError> {
    load(&format!(
        "add table inet {table}\ndelete table inet {table}\n"
    ))
}

/// Whether this worker's table is in the ruleset.
fn is_listed(table: &Table) -> Result<bool, NftError> {
    let listed = nft(&["list", "tables", "inet"], None)?;
    let line = format!("table inet {table}");
    Ok(listed.lines().any(|l| l.trim() == line))
}

fn listing(table: &Table) -> Result<serde_json::Value> {
    let raw = nft(&["-j", "-a", "list", "table", "inet", table.name()], None)?;
    serde_json::from_str(&raw).context("parsing nft's listing")
}

/// Remove one build's rules, returning what it was refused. `protocol` holds
/// the worker protocol's endpoints.
fn remove(table: &Table, build_id: i32, protocol: &[SocketAddr]) -> Result<Vec<Refusal>> {
    let found = installed(&listing(table)?, build_id, protocol);
    let script = removal_script(table, &found);
    if !script.is_empty() {
        load(&script)?;
    }
    Ok(found.refused)
}

/// Where the policy stands on this worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// `WORKER_BUILD_FIREWALL=0`: builds reach whatever the worker can.
    Off,
    /// The baseline is in place, and each build gets its own rules.
    Enforced,
    /// The policy cannot be applied, and builds run without it.
    Unprotected(Cause),
    /// The worker takes no builds, and refuses any it holds: the policy
    /// cannot be applied and `WORKER_BUILD_FIREWALL=required`, or the worker
    /// could not remove a table that would hold builds without their rules.
    Declining(Cause),
}

impl Status {
    /// Whether `other` is this status, for a cause of the same kind.
    fn is_like(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unprotected(a), Self::Unprotected(b))
            | (Self::Declining(a), Self::Declining(b)) => a.is_like(b),
            _ => std::mem::discriminant(self) == std::mem::discriminant(other),
        }
    }
}

/// The status of a worker in `mode` where the policy cannot be applied for
/// `cause`, before a worker in auto mode removes its table.
fn status_without(mode: Mode, cause: Cause) -> Status {
    match mode {
        Mode::Off => Status::Off,
        Mode::Auto => Status::Unprotected(cause),
        Mode::Required => Status::Declining(cause),
    }
}

/// The status of a worker in auto mode, without the policy for `cause`,
/// once it tried to remove its table (`removal`).
///
/// A table that cannot be removed would still refuse builds their
/// repository, so the worker then takes none.
fn after_removal(table: &Table, cause: Cause, removal: Result<(), NftError>) -> Status {
    match removal {
        Err(e) if e.reached_nftables() => {
            tracing::warn!(
                "the build network policy cannot be applied: {}",
                cause.explained()
            );
            Status::Declining(Cause::TableNotRemoved {
                table: table.name().to_string(),
                error: e.to_string(),
            })
        }
        Ok(()) | Err(_) => Status::Unprotected(cause),
    }
}

/// The status of a worker in `mode` where the policy cannot be applied for
/// `cause`. In auto mode the worker removes its table, so that its baseline
/// holds no build. Blocking.
fn fall_back(mode: Mode, table: &Table, cause: Cause) -> Status {
    match status_without(mode, cause) {
        Status::Unprotected(cause) => after_removal(table, cause, remove_table(table)),
        status => status,
    }
}

/// Put the policy in place, or fall back as `mode` asks. Blocking.
fn place(mode: Mode, table: &Table, cgroups: Option<&Hierarchy>, server: &ServerHosts) -> State {
    match put_in_place(table, cgroups, server) {
        Ok(protocol) => State::enforced(protocol),
        Err(cause) => State::new(fall_back(mode, table, cause)),
    }
}

/// What one build got from [`BuildNetwork::open`].
pub enum Opened {
    /// The policy is off by choice.
    Off,
    /// The build's rules are in place.
    Enforced(BuildRules),
    /// The build runs without the policy, for this cause.
    Unprotected(Cause),
}

impl Opened {
    /// The build's rules, when the policy holds it.
    #[must_use]
    pub fn rules(self) -> Option<BuildRules> {
        match self {
            Self::Enforced(rules) => Some(rules),
            Self::Off | Self::Unprotected(_) => None,
        }
    }
}

/// Who tells the server about the cause of a build without the policy
/// ([`BuildNetwork::claim_report`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    /// This build: no other build has told the server, or is telling it,
    /// since the status last changed.
    Claimed,
    /// Another build, or nobody: the status changed since this build opened.
    Taken,
}

/// The build network policy of this worker.
pub struct BuildNetwork {
    mode: Mode,
    table: Table,
    /// Where builds run, to put the policy in place again after a transient
    /// cause.
    cgroups: Option<Hierarchy>,
    server: ServerHosts,
    /// Held while a status is read and acted on, which includes every change
    /// to the table but a build's rules being removed: one build's reading
    /// and what it does on it never interleave with another's. Never held
    /// while a build's names resolve.
    state: Arc<tokio::sync::Mutex<State>>,
    /// Whether this run logged [`OLD_SERVER_WARNING`].
    is_old_server_warned: AtomicBool,
}

/// What the worker logs the first time that a job leaves out
/// `local_network`.
const OLD_SERVER_WARNING: &str = "the server sends no local-network decision, so it is older \
     than 0.7.0: builds may reach the local network, as with 0.6.0. Upgrade the server to keep \
     builds off it";

/// The status, and what goes with it.
#[derive(Debug, PartialEq, Eq)]
struct State {
    status: Status,
    /// Whether a build told the server the cause of the status, or claimed
    /// to.
    is_reported: bool,
    /// The worker protocol's endpoints, as resolved when the policy was put
    /// in place. Every build with access is refused them, whatever its own
    /// lookup finds.
    protocol: Vec<SocketAddr>,
}

impl State {
    const fn new(status: Status) -> Self {
        Self {
            status,
            is_reported: false,
            protocol: Vec::new(),
        }
    }

    /// The policy in place, with the worker protocol's endpoints resolved.
    const fn enforced(protocol: Vec<SocketAddr>) -> Self {
        Self {
            status: Status::Enforced,
            is_reported: false,
            protocol,
        }
    }

    /// Take the status of `new`, and say so when it changed. A cause of the
    /// kind recorded already, whose text may differ from one attempt to the
    /// next, changes nothing.
    fn record(&mut self, new: Self) {
        if self.status.is_like(&new.status) {
            return;
        }
        say(&new.status);
        *self = new;
    }

    /// Whether the status is a build without the policy, for a cause like
    /// `cause`.
    fn is_unprotected_for(&self, cause: &Cause) -> bool {
        matches!(&self.status, Status::Unprotected(c) if c.is_like(cause))
    }

    /// What a build gets while the policy is not enforced; `None` while it
    /// is.
    fn unenforced(&self) -> Option<Result<Opened>> {
        Some(match &self.status {
            Status::Enforced => return None,
            Status::Off => Ok(Opened::Off),
            Status::Declining(cause) => Err(anyhow::anyhow!("{}", cause.refusal())),
            Status::Unprotected(cause) => Ok(Opened::Unprotected(cause.clone())),
        })
    }
}

impl BuildNetwork {
    pub async fn status(&self) -> Status {
        self.state.lock().await.status.clone()
    }

    /// Why this worker takes no builds, when it cannot apply the policy and
    /// requires it, or could not remove its table.
    pub async fn declining_reason(&self) -> Option<String> {
        match self.status().await {
            Status::Declining(cause) => Some(cause.refusal()),
            Status::Off | Status::Enforced | Status::Unprotected(_) => None,
        }
    }

    /// Make `table` afresh with the baseline on the builds under `cgroups`
    /// and the `server`'s addresses, at startup, as `mode` asks. Blocking.
    #[must_use]
    pub fn install(
        mode: Mode,
        table: Table,
        cgroups: Option<&Hierarchy>,
        server: ServerHosts,
    ) -> Self {
        let state = match mode {
            Mode::Off => {
                // A `builds/` that outlived the last run is still matched by it.
                match remove_table(&table) {
                    Err(e) if e.reached_nftables() => {
                        let cause = Cause::TableNotRemoved {
                            table: table.name().to_string(),
                            error: e.to_string(),
                        };
                        tracing::warn!("{}", cause.explained());
                    }
                    Ok(()) | Err(_) => {}
                }
                tracing::warn!("{}", fallback::OFF_WARNING);
                State::new(Status::Off)
            }
            Mode::Auto | Mode::Required => {
                let state = place(mode, &table, cgroups, &server);
                match &state.status {
                    Status::Enforced => tracing::info!(
                        "Build network policy in place (table inet {table}): builds are \
                         matched by their cgroup"
                    ),
                    status => say(status),
                }
                state
            }
        };
        Self {
            mode,
            table,
            cgroups: cgroups.cloned(),
            server,
            state: Arc::new(tokio::sync::Mutex::new(state)),
            is_old_server_warned: AtomicBool::new(false),
        }
    }

    /// The warning for a job from a server older than 0.7.0, whose builds
    /// reach the local network: once per run, and `None` after that.
    pub fn old_server_warning(&self) -> Option<&'static str> {
        if self.is_old_server_warned.swap(true, Ordering::Relaxed) {
            return None;
        }
        Some(OLD_SERVER_WARNING)
    }

    /// Try again to put the policy in place, when it could not be for a
    /// cause that can go away by itself. Only while no build runs: the
    /// baseline would hold a running build without its own rules, which let
    /// it reach its repository and its own listeners.
    pub async fn retry(&self) {
        let mut state = self.state.lock().await;
        let cause = match &state.status {
            Status::Unprotected(cause) | Status::Declining(cause) if cause.is_transient() => cause,
            _ => return,
        };
        tracing::debug!("putting the build network policy in place again: {cause}");
        let (mode, table, cgroups, server) = (
            self.mode,
            self.table.clone(),
            self.cgroups.clone(),
            self.server.clone(),
        );
        let placed =
            tokio::task::spawn_blocking(move || place(mode, &table, cgroups.as_ref(), &server))
                .await;
        match placed {
            Ok(placed) => state.record(placed),
            Err(e) => {
                tracing::warn!("the task putting the build network policy in place died: {e}");
            }
        }
    }

    /// Claim the report of `cause` to the server, so that the builds that
    /// open meanwhile and after do not send it too.
    pub async fn claim_report(&self, cause: &Cause) -> Claim {
        let mut state = self.state.lock().await;
        if !state.is_unprotected_for(cause) || state.is_reported {
            return Claim::Taken;
        }
        state.is_reported = true;
        Claim::Claimed
    }

    /// Give back the claim on the report of `cause`, which did not go
    /// through, so that the next build sends it.
    pub async fn release_report(&self, cause: &Cause) {
        let mut state = self.state.lock().await;
        if state.is_unprotected_for(cause) {
            state.is_reported = false;
        }
    }

    /// Put one build's rules in place, after its cgroup exists and before it
    /// starts.
    ///
    /// When they do not load because the table is gone, as after a firewall
    /// reload that ran `flush ruleset`, a worker in auto mode runs that build
    /// and the next ones without the policy, and one that requires it takes
    /// no more builds.
    ///
    /// The names resolve, and the rules load, in a task that runs to the end
    /// even if this future is dropped: rules that it loads for a cancelled
    /// build come back in the guard that removes them, and are dropped.
    ///
    /// # Errors
    /// When the policy is required and cannot be applied, or the rules do not
    /// load into a table that is there, the build must not run: the baseline
    /// alone refuses the repository pacman needs, and leaves out the build's
    /// own listeners and its record of refusals.
    pub async fn open(
        &self,
        build_id: i32,
        cgroup: Option<&BuildCgroup>,
        inputs: Inputs,
    ) -> Result<Opened> {
        let known_protocol = {
            let state = self.state.lock().await;
            if let Some(opened) = state.unenforced() {
                return opened;
            }
            state.protocol.clone()
        };
        // An enforced policy has the builds' cgroup, which nftables can name.
        let cgroup = cgroup
            .and_then(BuildCgroup::name)
            .context("the build has no cgroup to match its network rules on")?;
        let build = Build {
            id: build_id,
            cgroup,
            mode: self.mode,
            table: self.table.clone(),
        };
        let (state, server) = (Arc::clone(&self.state), self.server.clone());
        tokio::task::spawn_blocking(move || {
            // Without the lock: a lookup can take seconds.
            let resolved = resolve_build(build.id, &server, &known_protocol, &inputs)?;
            let mut state = state.blocking_lock();
            // The status may have changed while the names resolved.
            if let Some(opened) = state.unenforced() {
                return opened;
            }
            build.load_rules(&mut state, &resolved)
        })
        .await
        .context("the network rules' task died")?
    }
}

/// Say what `status` means for builds, in the worker's log.
fn say(status: &Status) {
    match status {
        Status::Off => {}
        Status::Enforced => tracing::info!("Build network policy in place again"),
        Status::Unprotected(cause) => tracing::warn!("{}", cause.warning()),
        Status::Declining(cause) => {
            tracing::error!("This worker takes no builds: {}", cause.refusal());
        }
    }
}

/// Resolve one build's policy, the worker protocol's `known_protocol`
/// endpoints included, and read the host's links. Blocking: DNS.
///
/// # Errors
/// When the build's `pacman.conf` cannot be read.
fn resolve_build(
    build_id: i32,
    server: &ServerHosts,
    known_protocol: &[SocketAddr],
    inputs: &Inputs,
) -> Result<Resolved> {
    // What startup read is in the sets already: this only adds to it.
    let links = local::links().unwrap_or_else(|e| {
        tracing::warn!("build {build_id} is refused only the links read at startup: {e:#}");
        Vec::new()
    });
    let mut resolved = resolve(server, known_protocol, inputs)?;
    resolved.links = links;
    Ok(resolved)
}

/// One build whose rules go in place.
struct Build {
    id: i32,
    cgroup: CgroupName,
    mode: Mode,
    table: Table,
}

impl Build {
    /// Load the build's rules, with its policy `resolved`, under the lock of
    /// `state`, which a table found gone changes. Blocking.
    ///
    /// # Errors
    /// When they do not load into a table that is there, or the table is gone
    /// and the policy is required.
    fn load_rules(self, state: &mut State, resolved: &Resolved) -> Result<Opened> {
        let e = match load_build(self.table.clone(), self.id, &self.cgroup, resolved) {
            Ok(rules) => return Ok(Opened::Enforced(rules)),
            Err(e) => e,
        };
        if !matches!(is_listed(&self.table), Ok(false)) {
            return Err(e);
        }
        let cause = Cause::TableRemoved(self.table.name().to_string());
        // The policy was enforced, so the mode is auto or required.
        if self.mode == Mode::Required {
            state.record(State::new(Status::Declining(cause.clone())));
            return Err(e.context(cause.refusal()));
        }
        tracing::warn!("build {}'s network rules did not load: {e:#}", self.id);
        state.record(State::new(Status::Unprotected(cause.clone())));
        Ok(Opened::Unprotected(cause))
    }
}

/// Load one build's rules, its policy `resolved`. Blocking.
///
/// They come back in the guard that removes them, so a build cancelled
/// meanwhile still has them removed when this result is dropped.
fn load_build(
    table: Table,
    build_id: i32,
    cgroup: &CgroupName,
    resolved: &Resolved,
) -> Result<BuildRules> {
    // A chain left by an earlier attempt under the same id.
    let _ = remove(&table, build_id, &[]);
    let script = local_script(&table, &resolved.links, &resolved.server)
        + &build_script(&table, build_id, cgroup, &resolved.policy);
    load(&script).context("loading the build's network rules")?;
    Ok(BuildRules {
        table,
        build_id,
        protocol: resolved.policy.protocol.clone(),
        skipped: resolved.skipped.clone(),
        open: true,
    })
}

/// Make the table afresh, and check that it holds a process in the builds'
/// cgroup. Blocking. Returns the worker protocol's endpoints that it
/// resolved.
///
/// # Errors
/// With why, when builds cannot be matched by their cgroup here, `nft` cannot
/// change the ruleset, the server's hosts do not resolve, or the host's links
/// cannot be read.
fn put_in_place(
    table: &Table,
    cgroups: Option<&Hierarchy>,
    server: &ServerHosts,
) -> Result<Vec<SocketAddr>, Cause> {
    let hierarchy = cgroups.ok_or(Cause::NoCgroup)?;
    let builds = hierarchy
        .builds_name()
        .ok_or_else(|| Cause::UnquotableCgroup(hierarchy.builds_dir().to_path_buf()))?;
    let server = server_addrs(server)?;
    let links = local::links().map_err(|e| Cause::LinksUnreadable(format!("{e:#}")))?;
    load(&(baseline_script(table, &builds) + &local_script(table, &links, &server.addrs)))
        .map_err(|e| match e {
            NftError::NoSudo(e) => Cause::SudoMissing(e),
            NftError::Missing(e) => Cause::NftMissing(e),
            NftError::Denied(e) => Cause::NftDenied(e),
            NftError::SetuidIgnored(e) => Cause::SetuidIgnored(e),
            NftError::Unsupported(e) => Cause::NftUnsupported(e),
            // What the baseline adds to an ordinary table is its match on
            // the builds' cgroup.
            NftError::Failed(e) => Cause::CgroupMatchRefused(e),
        })?;
    match probe(hierarchy) {
        Ok(Probe::Refused) => Ok(server.protocol),
        Ok(Probe::Connected) => Err(Cause::ProbeConnected),
        Err(e) => Err(Cause::ProbeFailed(format!("{e:#}"))),
    }
}

/// What a process in the builds' cgroup got when it connected to a listener
/// of the worker's on loopback.
enum Probe {
    /// The connection was refused, as the baseline refuses it.
    Refused,
    Connected,
}

/// Check that the baseline holds a process in the builds' cgroup: one placed
/// there connects to a listener of the worker's on loopback, which the
/// baseline refuses with a reset.
///
/// # Errors
/// When the check could not be made, or the connection failed some other way:
/// neither says the rules hold.
fn probe(hierarchy: &Hierarchy) -> Result<Probe> {
    let listener = TcpListener::bind("127.0.0.1:0").context("binding a listener")?;
    let port = listener.local_addr()?.port();
    let cgroup = hierarchy.scratch("network-probe")?;
    let handle = cgroup.procs_handle()?;
    match connect_from(&handle, port)? {
        Connect::Connected => Ok(Probe::Connected),
        Connect::Failed(e) if e.raw_os_error() == Some(libc::ECONNREFUSED) => Ok(Probe::Refused),
        // What `connect` says once `SO_SNDTIMEO` runs out.
        Connect::Failed(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => anyhow::bail!(
            "a connection from the builds' cgroup got no answer within {} s",
            CONNECT_TIMEOUT.tv_sec
        ),
        Connect::Failed(e) => Err(e).context("connecting from the builds' cgroup"),
    }
}

/// How a connection made from another cgroup went.
enum Connect {
    Connected,
    Failed(std::io::Error),
}

/// The exit statuses of [`connect_from`]'s child, besides the `errno` of a
/// failed `connect`, which is always below them.
const CHILD_CONNECTED: i32 = 0;
const CHILD_NOT_JOINED: i32 = 250;
const CHILD_NO_SOCKET: i32 = 251;

/// How long the child waits for its connection. Without it, a connection that
/// the rules dropped rather than refused would wait out TCP's own timeout.
const CONNECT_TIMEOUT: libc::timeval = libc::timeval {
    tv_sec: 5,
    tv_usec: 0,
};

/// Connect to `127.0.0.1:port` from a child placed in the cgroup behind
/// `handle`.
///
/// A forked child, not a program: the socket has to be made inside the
/// cgroup, and its `errno` is the answer.
fn connect_from(handle: &OwnedFd, port: u16) -> Result<Connect> {
    let addr = libc::sockaddr_in {
        sin_family: libc::sa_family_t::try_from(libc::AF_INET)?,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: the child only runs `connect_in_child`, which makes
    // async-signal-safe calls on values made before the fork, and leaves with
    // `_exit`.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // SAFETY: in the child, as `connect_in_child` requires.
        unsafe { libc::_exit(connect_in_child(handle, &addr)) }
    }
    anyhow::ensure!(pid > 0, "forking: {}", std::io::Error::last_os_error());
    let mut status = 0;
    loop {
        // SAFETY: waits for the child forked above, into a local.
        if unsafe { libc::waitpid(pid, &raw mut status, 0) } == pid {
            break;
        }
        let e = std::io::Error::last_os_error();
        anyhow::ensure!(
            e.kind() == std::io::ErrorKind::Interrupted,
            "waiting for the connecting child: {e}"
        );
    }
    anyhow::ensure!(
        libc::WIFEXITED(status),
        "the connecting child ended with signal {}",
        libc::WTERMSIG(status)
    );
    Ok(match libc::WEXITSTATUS(status) {
        CHILD_CONNECTED => Connect::Connected,
        CHILD_NOT_JOINED => anyhow::bail!("the connecting child could not join its cgroup"),
        CHILD_NO_SOCKET => anyhow::bail!("the connecting child could not open a socket"),
        errno => Connect::Failed(std::io::Error::from_raw_os_error(errno)),
    })
}

/// The child's side of [`connect_from`]: its exit status.
///
/// # Safety
/// Only in a child just forked from this threaded process: every call here is
/// async-signal-safe, and nothing allocates.
unsafe fn connect_in_child(handle: &OwnedFd, addr: &libc::sockaddr_in) -> i32 {
    // SAFETY: the caller is a freshly forked child.
    if unsafe { BuildCgroup::join_current_process(handle) }.is_err() {
        return CHILD_NOT_JOINED;
    }
    // SAFETY: plain system calls on values this function owns or borrows.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return CHILD_NO_SOCKET;
        }
        let timeout = CONNECT_TIMEOUT;
        #[allow(clippy::cast_possible_truncation)]
        let timeout_len = size_of::<libc::timeval>() as libc::socklen_t;
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&raw const timeout).cast(),
            timeout_len,
        );
        #[allow(clippy::cast_possible_truncation)]
        let addr_len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        if libc::connect(fd, std::ptr::from_ref(addr).cast(), addr_len) == 0 {
            CHILD_CONNECTED
        } else {
            std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(CHILD_NO_SOCKET)
        }
    }
}

/// One build's rules while they are in place. Removed when dropped.
pub struct BuildRules {
    table: Table,
    build_id: i32,
    /// The worker protocol's endpoints, which its refusals are told apart by.
    protocol: Vec<SocketAddr>,
    skipped: Vec<String>,
    open: bool,
}

impl BuildRules {
    /// Allowlist entries left out because their names did not resolve.
    #[must_use]
    pub fn skipped(&self) -> &[String] {
        &self.skipped
    }

    /// Remove the rules once the build is over, returning what it was
    /// refused.
    pub async fn close(mut self) -> Vec<Refusal> {
        self.open = false;
        let build_id = self.build_id;
        let table = self.table.clone();
        let protocol = std::mem::take(&mut self.protocol);
        let refused =
            tokio::task::spawn_blocking(move || remove(&table, build_id, &protocol)).await;
        match refused {
            Ok(Ok(refused)) => refused,
            Ok(Err(e)) => {
                tracing::warn!("could not remove build {build_id}'s network rules: {e:#}");
                Vec::new()
            }
            Err(e) => {
                tracing::warn!("the task removing build {build_id}'s network rules died: {e}");
                Vec::new()
            }
        }
    }
}

impl Drop for BuildRules {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let build_id = self.build_id;
        let table = self.table.clone();
        let removal = move || {
            if let Err(e) = remove(&table, build_id, &[]) {
                tracing::warn!("could not remove build {build_id}'s network rules: {e:#}");
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(removal);
        } else {
            removal();
        }
    }
}

/// A refusal as the build's log says it.
#[must_use]
pub fn explain(refusal: &Refusal) -> String {
    if refusal.is_worker_protocol {
        return format!("{refusal}: the server's worker protocol, which builds never reach");
    }
    format!(
        "{refusal}: a local address; if the build needs it, the worker's \
         WORKER_BUILD_ALLOW can allow it (host:port)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cgroup(path: &str) -> CgroupName {
        CgroupName {
            path: path.to_string(),
            level: path.split('/').count(),
        }
    }

    /// A worker's table, named after its fingerprint.
    fn table() -> Table {
        Table::for_worker("5e1f0a2b3c4d5e6f7a8b9c0d1e2f3a4b")
    }

    fn ip(addr: &str) -> IpAddr {
        addr.parse().unwrap()
    }

    fn sock(addr: &str) -> SocketAddr {
        addr.parse().unwrap()
    }

    /// The compose deployment: the server, its repository and its worker
    /// protocol on one address, Docker's resolver, a LAN mirror.
    fn compose() -> Policy {
        Policy {
            resolvers: vec![ip("127.0.0.11")],
            allowed: vec![sock("172.18.0.2:8081"), sock("192.168.1.5:7878")],
            protocol: vec![sock("172.18.0.2:8083")],
            local_network: LocalNetwork::Refused,
        }
    }

    fn rules(script: &str, chain: &str) -> Vec<String> {
        let prefix = format!("add rule inet {} {chain} ", table());
        script
            .lines()
            .filter_map(|l| l.strip_prefix(&prefix))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn the_baseline_matches_builds_and_refuses_local_destinations() {
        let script = baseline_script(
            &table(),
            &cgroup("system.slice/aurcache-worker.service/builds"),
        );
        assert!(script.starts_with(
            "add table inet aurcache_worker_5e1f0a2b3c4d5e6f\n\
             delete table inet aurcache_worker_5e1f0a2b3c4d5e6f\n"
        ));
        assert!(script.contains(
            "socket cgroupv2 level 3 \"system.slice/aurcache-worker.service/builds\" jump builds"
        ));
        let builds = script
            .split("chain builds {")
            .nth(1)
            .and_then(|s| s.split("chain each_build {").next())
            .unwrap();
        // Established first, each build's own rules next, the refusals last.
        let order = [
            "ct state established,related accept",
            "jump each_build",
            "fib daddr type local goto refuse",
            "ip daddr {",
            "ip daddr @local4 goto refuse",
            "ip6 daddr {",
            "ip6 daddr @local6 goto refuse",
        ];
        let positions: Vec<_> = order.iter().map(|r| builds.find(r).unwrap()).collect();
        assert!(positions.is_sorted(), "{builds}");
        for range in [
            "192.168.0.0/16",
            "100.64.0.0/10",
            "240.0.0.0/4",
            "fc00::/7",
            "fe80::/10",
        ] {
            assert!(builds.contains(range), "{range} is missing: {builds}");
        }
        assert!(
            script.contains("set local4 {\n\t\ttype ipv4_addr; flags interval; auto-merge;\n\t}")
        );
        assert!(
            script.contains("set local6 {\n\t\ttype ipv6_addr; flags interval; auto-merge;\n\t}")
        );
        assert!(script.contains("reject with tcp reset"));
    }

    #[test]
    fn the_allowlist_names_exact_endpoints_before_the_local_refusal() {
        let script = build_script(&table(), 42, &cgroup("builds/build-42"), &compose());
        let chain = rules(&script, "build-42");
        let allow = chain
            .iter()
            .position(|r| r.ends_with("accept") && r.contains(". ct original proto-dst {"))
            .unwrap();
        let local = chain
            .iter()
            .position(|r| r.starts_with("fib daddr type local"))
            .unwrap();
        assert!(allow < local, "{chain:#?}");
        assert_eq!(
            chain[allow],
            "meta l4proto { tcp, udp } ct original ip daddr . ct original proto-dst \
             { 172.18.0.2 . 8081, 192.168.1.5 . 7878 } accept"
        );
        assert!(
            !chain
                .iter()
                .any(|r| r.contains("8080") || r.contains("8083")),
            "{chain:#?}"
        );
    }

    /// A build that may reach the local network is refused the worker
    /// protocol after its allowlist, then accepts every destination but
    /// loopback, each before and after NAT, ahead of the rule that marks the
    /// worker host's addresses and the local ranges' refusal. Loopback goes
    /// on to those rules, as in a build without access, which has neither.
    #[test]
    fn the_local_network_is_accepted_but_loopback_and_the_worker_protocol() {
        let policy = Policy {
            local_network: LocalNetwork::Reachable,
            ..compose()
        };
        let chain = rules(
            &build_script(&table(), 42, &cgroup("builds/build-42"), &policy),
            "build-42",
        );
        let position = |rule: &str| chain.iter().position(|r| r == rule);
        let allow = chain
            .iter()
            .position(|r| r.contains(". ct original proto-dst {") && r.ends_with("accept"))
            .unwrap();
        let protocol = position(
            "meta l4proto { tcp, udp } ct original ip daddr . ct original proto-dst \
             { 172.18.0.2 . 8083 } goto build-42-refuse",
        )
        .expect("a refusal of the worker protocol");
        let protocol_after_nat = position(
            "meta l4proto { tcp, udp } ip daddr . th dport { 172.18.0.2 . 8083 } \
             goto build-42-refuse",
        )
        .expect("a refusal of the worker protocol after NAT");
        let v4 = position("ct original ip daddr != 127.0.0.0/8 ip daddr != 127.0.0.0/8 accept")
            .expect("an IPv4 accept");
        let v6 = position("ct original ip6 daddr != ::1 ip6 daddr != ::1 accept")
            .expect("an IPv6 accept");
        let mark = chain
            .iter()
            .position(|r| r.starts_with("fib daddr type local"))
            .unwrap();
        assert!(
            [allow, protocol, protocol_after_nat, v4, v6, mark].is_sorted(),
            "{chain:#?}"
        );
        // No IPv6 endpoint, so no IPv6 refusal.
        assert_eq!(
            chain.iter().filter(|r| r.contains("8083")).count(),
            2,
            "{chain:#?}"
        );

        let without = rules(
            &build_script(&table(), 42, &cgroup("builds/build-42"), &compose()),
            "build-42",
        );
        assert!(
            !without
                .iter()
                .any(|r| r.contains("daddr != ") || r.contains("8083")),
            "{without:#?}"
        );
    }

    /// A worker protocol on the repository's `address:port`, as behind one
    /// TLS passthrough on 443: the allowlist accepts it first, so the
    /// repository stays reachable to a build with access.
    #[test]
    fn a_worker_protocol_shared_with_the_repository_stays_reachable() {
        let policy = Policy {
            allowed: vec![sock("203.0.113.9:443")],
            protocol: vec![sock("203.0.113.9:443")],
            local_network: LocalNetwork::Reachable,
            ..Policy::default()
        };
        let chain = rules(
            &build_script(&table(), 42, &cgroup("builds/build-42"), &policy),
            "build-42",
        );
        let position = |end: &str| {
            chain
                .iter()
                .position(|r| r.contains("{ 203.0.113.9 . 443 }") && r.ends_with(end))
                .unwrap()
        };
        assert!(
            position("accept") < position("goto build-42-refuse"),
            "{chain:#?}"
        );
    }

    #[test]
    fn dns_is_matched_as_the_build_asked_for_it() {
        let chain = rules(
            &build_script(&table(), 42, &cgroup("builds/build-42"), &compose()),
            "build-42",
        );
        assert_eq!(
            chain[0],
            "meta l4proto { tcp, udp } ct original ip daddr { 127.0.0.11 } \
             ct original proto-dst 53 accept"
        );
    }

    #[test]
    fn a_builds_own_listeners_are_told_apart_on_the_way_in() {
        let script = build_script(&table(), 42, &cgroup("builds/build-42"), &compose());
        let chain = rules(&script, "build-42");
        let mark = format!("{:#010x}", table().mark(42));
        let local = chain
            .iter()
            .position(|r| *r == format!("fib daddr type local meta mark set {mark} accept"))
            .unwrap();
        let ranges = chain
            .iter()
            .position(|r| r.starts_with("ip daddr {") && r.ends_with("goto build-42-refuse"))
            .unwrap();
        assert!(local < ranges);
        // The host's links and the server's other ports are refused, and
        // recorded, as the build's own.
        for links in [
            "ip daddr @local4 goto build-42-refuse",
            "ip6 daddr @local6 goto build-42-refuse",
        ] {
            let at = chain.iter().position(|r| r == links).unwrap();
            assert!(local < at, "{chain:#?}");
        }
        assert_eq!(
            rules(&script, "each_build_in"),
            [
                format!(
                    "meta mark {mark} socket cgroupv2 level 2 \"builds/build-42\" accept \
                     comment \"build-42\""
                ),
                format!("meta mark {mark} goto build-42-refuse comment \"build-42\""),
            ]
        );
        assert_eq!(
            rules(&script, "each_build"),
            ["socket cgroupv2 level 2 \"builds/build-42\" jump build-42 comment \"build-42\""]
        );
    }

    #[test]
    fn refusals_are_recorded_apart_from_the_refusal() {
        let script = build_script(&table(), 42, &cgroup("builds/build-42"), &compose());
        assert!(script.contains(
            "add set inet aurcache_worker_5e1f0a2b3c4d5e6f build-42-refused4 \
             { type ipv4_addr . inet_proto . inet_service; flags dynamic; size 1024; }"
        ));
        let refuse = rules(&script, "build-42-refuse");
        assert_eq!(refuse.len(), 3);
        assert!(refuse[0].contains("add @build-42-refused4"));
        assert!(refuse[1].contains("add @build-42-refused6"));
        assert_eq!(refuse[2], "goto refuse");
    }

    #[test]
    fn an_empty_family_gets_no_rules() {
        let policy = Policy {
            allowed: vec![sock("10.0.0.2:8081")],
            ..Policy::default()
        };
        let chain = rules(
            &build_script(&table(), 3, &cgroup("builds/build-3"), &policy),
            "build-3",
        );
        let allowing: Vec<&String> = chain.iter().filter(|r| r.contains("ct original")).collect();
        assert_eq!(
            allowing,
            [
                "meta l4proto { tcp, udp } ct original ip daddr . ct original proto-dst \
              { 10.0.0.2 . 8081 } accept"
            ]
        );
    }

    /// Workers sharing a network namespace each make and remove their own
    /// table, and only it.
    #[test]
    fn a_workers_table_is_named_after_it() {
        assert_eq!(table().name(), "aurcache_worker_5e1f0a2b3c4d5e6f");
        assert_eq!(
            Table::for_worker("AB:CD-ef01").name(),
            "aurcache_worker_abcdef01"
        );
        let other = Table::for_worker("0000ffff0000ffff");
        let script = baseline_script(&other, &cgroup("builds"));
        assert!(script.contains("delete table inet aurcache_worker_0000ffff0000ffff\n"));
        assert!(!script.contains(table().name()));
        let build = build_script(&other, 1, &cgroup("builds/build-1"), &compose());
        assert!(
            build
                .lines()
                .all(|l| l.contains(" inet aurcache_worker_0000ffff0000ffff ")),
            "{build}"
        );
    }

    /// The local sets hold the host's links and the server's hosts, wherever
    /// those are. They are only ever added to, so a later reading cannot take
    /// anything out of the sets every build shares; nftables refuses an
    /// element list with nothing in it.
    #[test]
    fn the_local_sets_are_only_added_to() {
        let links = [
            "203.0.113.0/24".parse().unwrap(),
            "10.9.0.0/22".parse().unwrap(),
        ];
        assert_eq!(
            local_script(
                &table(),
                &links,
                &[ip("198.51.100.7"), ip("10.9.2.4"), ip("2001:db8:56:2::10")]
            ),
            "add element inet aurcache_worker_5e1f0a2b3c4d5e6f local4 \
             { 10.9.0.0/22, 10.9.2.4/32, 198.51.100.7/32, 203.0.113.0/24 }\n\
             add element inet aurcache_worker_5e1f0a2b3c4d5e6f local6 { 2001:db8:56:2::10/128 }\n"
        );
        assert_eq!(local_script(&table(), &[], &[]), "");
    }

    #[test]
    fn a_link_is_its_address_under_its_netmask() {
        let prefix = |addr, mask: Option<&str>| local::prefix(ip(addr), mask.map(ip));
        let net = |net: &str| Some(net.parse().unwrap());
        assert_eq!(
            prefix("203.0.113.9", Some("255.255.255.0")),
            net("203.0.113.0/24")
        );
        assert_eq!(
            prefix("2001:db8::9", Some("ffff:ffff::")),
            net("2001:db8::/32")
        );
        assert_eq!(prefix("198.51.100.7", None), net("198.51.100.7/32"));
        assert_eq!(prefix("203.0.113.9", Some("0.0.0.0")), None);
    }

    /// The inputs of a build whose `pacman.conf` names its repository at
    /// `repo`, `host:port`.
    fn inputs_in(dir: &Path, repo: &str) -> Inputs {
        let pacman_conf = dir.join("pacman.conf");
        let conf = format!("[options]\n\n[aurcache]\nServer = http://{repo}/$arch\n");
        std::fs::write(&pacman_conf, conf).unwrap();
        Inputs {
            allow: Vec::new(),
            pacman_conf,
            mirrorlist: None,
            local_network: LocalNetwork::Refused,
        }
    }

    fn endpoint(host: &str, port: u16) -> Endpoint {
        Endpoint {
            host: host.to_string(),
            port,
        }
    }

    /// The worker protocol's host is refused but for nothing, beside the
    /// repository's, which the build's `pacman.conf` allows at its port. The
    /// worker protocol's own endpoint is what a build with access is refused.
    #[test]
    fn the_server_is_its_repositorys_host_and_its_protocols() {
        let dir = tempfile::tempdir().unwrap();
        let server = ServerHosts {
            repo: Some(endpoint("127.0.0.2", 8081)),
            protocol: Some(endpoint("127.0.0.3", 8083)),
        };
        let resolved = resolve(&server, &[], &inputs_in(dir.path(), "127.0.0.2:8081")).unwrap();
        assert_eq!(resolved.server, [ip("127.0.0.2"), ip("127.0.0.3")]);
        assert_eq!(resolved.policy.allowed, [sock("127.0.0.2:8081")]);
        assert_eq!(resolved.policy.protocol, [sock("127.0.0.3:8083")]);
        assert_eq!(
            server_addrs(&server).unwrap(),
            ServerAddrs {
                addrs: vec![ip("127.0.0.2"), ip("127.0.0.3")],
                protocol: vec![sock("127.0.0.3:8083")],
            }
        );
    }

    /// A build is refused the worker protocol's endpoints that startup
    /// resolved, beside those that its own lookup finds, so a lookup that
    /// fails for the build never opens the worker protocol.
    #[test]
    fn the_worker_protocol_resolved_at_startup_stays_refused() {
        let dir = tempfile::tempdir().unwrap();
        let inputs = inputs_in(dir.path(), "127.0.0.2:8081");
        let known = [sock("127.0.0.3:8083"), sock("[::1]:8083")];
        let unresolved = ServerHosts {
            repo: Some(endpoint("127.0.0.2", 8081)),
            protocol: Some(endpoint("does-not-resolve.invalid", 8083)),
        };
        let resolved = resolve(&unresolved, &known, &inputs).unwrap();
        assert_eq!(
            resolved.policy.protocol,
            [sock("127.0.0.3:8083"), sock("[::1]:8083")]
        );
        assert_eq!(
            resolved.server,
            [ip("127.0.0.2"), ip("127.0.0.3"), ip("::1")]
        );

        let resolved_again = ServerHosts {
            protocol: Some(endpoint("127.0.0.3", 8083)),
            ..unresolved
        };
        let resolved = resolve(&resolved_again, &known, &inputs).unwrap();
        assert_eq!(
            resolved.policy.protocol,
            [sock("127.0.0.3:8083"), sock("[::1]:8083")]
        );
    }

    /// A server's host that does not resolve at startup leaves the worker
    /// without a policy. For a build it only adds nothing, and a repository
    /// left out says so in the build's log.
    #[test]
    fn a_server_host_that_does_not_resolve_only_matters_at_startup() {
        for server in [
            ServerHosts {
                repo: Some(endpoint("does-not-resolve.invalid", 8081)),
                protocol: None,
            },
            ServerHosts {
                repo: Some(endpoint("127.0.0.2", 8081)),
                protocol: Some(endpoint("does-not-resolve.invalid", 8083)),
            },
        ] {
            assert!(
                matches!(
                    server_addrs(&server),
                    Err(Cause::ServerUnresolved(e)) if e.starts_with("does-not-resolve.invalid: ")
                ),
                "{server:?}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let server = ServerHosts {
            repo: Some(endpoint("does-not-resolve.invalid", 8081)),
            protocol: Some(endpoint("127.0.0.3", 8083)),
        };
        let inputs = inputs_in(dir.path(), "does-not-resolve.invalid:8081");
        let resolved = resolve(&server, &[], &inputs).unwrap();
        assert_eq!(resolved.server, [ip("127.0.0.3")]);
        assert!(resolved.policy.allowed.is_empty());
        assert!(
            resolved.skipped.len() == 1
                && resolved.skipped[0].starts_with("does-not-resolve.invalid:8081: "),
            "{:?}",
            resolved.skipped
        );
    }

    /// An [`NftError`] variant, made from its text.
    type Variant = fn(String) -> NftError;

    /// What `nft` says sorts into what the operator can do about it.
    #[test]
    fn nft_errors_are_sorted_by_their_fix() {
        let cases: [(&str, Variant); 9] = [
            ("sudo: nft: command not found", NftError::Missing),
            ("sudo: a password is required", NftError::Denied),
            (
                "netlink: Error: cache initialization failed: Operation not permitted",
                NftError::Denied,
            ),
            (
                "netlink: Error: cache initialization failed: Protocol not supported",
                NftError::Unsupported,
            ),
            (
                "Error: Could not process rule: No such file or directory\n\
                 socket cgroupv2 level 2 \"a/builds\" jump builds",
                NftError::Failed,
            ),
            (
                "sudo: The \"no new privileges\" flag is set, which prevents sudo from \
                 running as root.\nsudo: If sudo is running in a container, you may need to \
                 adjust the container configuration to disable the flag.",
                NftError::SetuidIgnored,
            ),
            (
                "sudo: effective uid is not 0, is /usr/bin/sudo on a file system with the \
                 'nosuid' option set or an NFS file system without root privileges?",
                NftError::SetuidIgnored,
            ),
            // Sudo goes on after this line, and what follows is the answer.
            (
                "sudo: setrlimit(RLIMIT_CORE): Operation not permitted\n\
                 Error: Could not process rule: No such file or directory",
                NftError::Failed,
            ),
            (
                "sudo: setrlimit(RLIMIT_CORE): Operation not permitted\n\
                 sudo: nft: command not found",
                NftError::Missing,
            ),
        ];
        for (stderr, expected) in cases {
            assert_eq!(
                std::mem::discriminant(&NftError::classify(stderr)),
                std::mem::discriminant(&expected(String::new())),
                "{stderr}"
            );
        }
        assert_eq!(
            NftError::classify(
                "sudo: setrlimit(RLIMIT_CORE): Operation not permitted\nError: no such table\n"
            ),
            NftError::Failed("Error: no such table".to_string())
        );
    }

    /// The allowlist comes first, so the repository's own `address:port`
    /// passes before its host's other ports are refused.
    #[test]
    fn the_repository_passes_before_its_host_is_refused() {
        let script = build_script(&table(), 42, &cgroup("builds/build-42"), &compose());
        let chain = rules(&script, "build-42");
        let allowed = chain
            .iter()
            .position(|r| r.contains("daddr . ct original proto-dst"))
            .unwrap();
        let repo = chain
            .iter()
            .position(|r| r == "ip daddr @local4 goto build-42-refuse")
            .unwrap();
        assert!(allowed < repo, "{chain:#?}");
    }

    /// A worker's builds are marked apart from each other.
    #[test]
    fn the_mark_carries_the_build_under_the_tag() {
        for build_id in [1, 42, 0x0123_4567] {
            assert_eq!(table().mark(build_id) & MARK_MASK, MARK_TAG);
            assert_ne!(table().mark(build_id), table().mark(build_id + 1));
        }
        assert_eq!(table().mark(42), MARK_TAG | 42);
    }

    /// A marked packet that no build names is left alone: the input hook
    /// only refuses what a build's own rules say is its.
    #[test]
    fn the_input_hook_claims_only_its_own_builds_marks() {
        let script = baseline_script(&table(), &cgroup("builds"));
        let input = script
            .split("chain input {")
            .nth(1)
            .and_then(|s| s.split("chain each_build_in {").next())
            .unwrap();
        assert!(input.contains("jump each_build_in"), "{input}");
        assert!(!input.contains("refuse"), "{input}");
    }

    /// What `nft -j -a list table` prints, trimmed.
    fn listing_json() -> serde_json::Value {
        serde_json::json!({"nftables": [
            {"metainfo": {"version": "1.1.7"}},
            {"table": {"family": "inet", "name": "aurcache_worker_5e1f0a2b3c4d5e6f", "handle": 1}},
            {"chain": {"family": "inet", "table": "aurcache_worker_5e1f0a2b3c4d5e6f", "name": "each_build", "handle": 3}},
            {"chain": {"family": "inet", "table": "aurcache_worker_5e1f0a2b3c4d5e6f", "name": "build-42-refuse", "handle": 18}},
            {"chain": {"family": "inet", "table": "aurcache_worker_5e1f0a2b3c4d5e6f", "name": "build-42", "handle": 25}},
            {"chain": {"family": "inet", "table": "aurcache_worker_5e1f0a2b3c4d5e6f", "name": "build-420", "handle": 26}},
            {"set": {"family": "inet", "name": "build-42-refused4", "table": "aurcache_worker_5e1f0a2b3c4d5e6f",
                "type": ["ipv4_addr", "inet_proto", "inet_service"], "handle": 16, "flags": ["dynamic"],
                "elem": [{"concat": ["10.0.0.2", "tcp", 8080]}, {"elem": {"val": {"concat": ["10.0.0.2", "tcp", 8083]}}}]}},
            {"set": {"family": "inet", "name": "build-42-refused6", "table": "aurcache_worker_5e1f0a2b3c4d5e6f",
                "type": ["ipv6_addr", "inet_proto", "inet_service"], "handle": 17, "flags": ["dynamic"]}},
            {"rule": {"family": "inet", "table": "aurcache_worker_5e1f0a2b3c4d5e6f", "chain": "each_build", "handle": 35, "comment": "build-42", "expr": []}},
            {"rule": {"family": "inet", "table": "aurcache_worker_5e1f0a2b3c4d5e6f", "chain": "each_build", "handle": 36, "comment": "build-420", "expr": []}},
            {"rule": {"family": "inet", "table": "aurcache_worker_5e1f0a2b3c4d5e6f", "chain": "each_build_in", "handle": 37, "comment": "build-42", "expr": []}},
        ]})
    }

    #[test]
    fn a_builds_rules_are_found_by_name_and_nothing_else() {
        let found = installed(&listing_json(), 42, &[sock("10.0.0.2:8083")]);
        assert_eq!(
            found.rules,
            [
                RuleHandle {
                    chain: "each_build".to_string(),
                    handle: 35
                },
                RuleHandle {
                    chain: "each_build_in".to_string(),
                    handle: 37
                },
            ]
        );
        assert_eq!(found.chains, ["build-42", "build-42-refuse"]);
        assert_eq!(found.sets, ["build-42-refused4", "build-42-refused6"]);
        assert_eq!(
            found
                .refused
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["10.0.0.2:8080/tcp", "10.0.0.2:8083/tcp"]
        );
        assert_eq!(
            found
                .refused
                .iter()
                .map(|r| r.is_worker_protocol)
                .collect::<Vec<_>>(),
            [false, true]
        );
    }

    #[test]
    fn removal_takes_the_hooks_before_the_chains() {
        let script = removal_script(&table(), &installed(&listing_json(), 42, &[]));
        assert_eq!(
            script,
            "delete rule inet aurcache_worker_5e1f0a2b3c4d5e6f each_build handle 35\n\
             delete rule inet aurcache_worker_5e1f0a2b3c4d5e6f each_build_in handle 37\n\
             flush chain inet aurcache_worker_5e1f0a2b3c4d5e6f build-42\n\
             flush chain inet aurcache_worker_5e1f0a2b3c4d5e6f build-42-refuse\n\
             delete chain inet aurcache_worker_5e1f0a2b3c4d5e6f build-42\n\
             delete chain inet aurcache_worker_5e1f0a2b3c4d5e6f build-42-refuse\n\
             delete set inet aurcache_worker_5e1f0a2b3c4d5e6f build-42-refused4\n\
             delete set inet aurcache_worker_5e1f0a2b3c4d5e6f build-42-refused6\n"
        );
        assert_eq!(
            removal_script(&table(), &installed(&listing_json(), 7, &[])),
            ""
        );
    }

    #[test]
    fn resolvers_come_from_nameserver_lines() {
        let conf = "# comment\nsearch lan\nnameserver 127.0.0.53\nnameserver fe80::1%eth0\n\
                    nameserver 127.0.0.53\noptions edns0\n";
        assert_eq!(resolvers(conf), [ip("127.0.0.53"), ip("fe80::1")]);
        assert_eq!(resolvers("search lan\n"), [ip("127.0.0.1")]);
    }

    #[test]
    fn a_build_may_use_the_hosts_resolvers_and_resolveds_stub() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("resolv.conf");
        let stub = dir.path().join("stub-resolv.conf");
        assert_eq!(build_resolvers(&host, &stub), [ip("127.0.0.1")]);
        std::fs::write(&host, "nameserver 192.168.1.1").unwrap();
        assert_eq!(build_resolvers(&host, &stub), [ip("192.168.1.1")]);

        std::fs::write(&stub, "nameserver 127.0.0.53\noptions edns0 trust-ad\n").unwrap();
        assert_eq!(
            build_resolvers(&host, &stub),
            [ip("127.0.0.53"), ip("192.168.1.1")]
        );
        std::fs::write(&host, "search lan\n").unwrap();
        assert_eq!(
            build_resolvers(&host, &stub),
            [ip("127.0.0.1"), ip("127.0.0.53")]
        );
    }

    #[test]
    fn mirrors_are_the_servers_pacman_is_pointed_at() {
        let conf = "[options]\nHoldPkg = pacman\n\n[core]\nInclude = /etc/pacman.d/mirrorlist\n\n\
                    [aurcache]\nSigLevel = Optional TrustAll\nServer = http://aurcache:8081/$arch\n\n\
                    [local]\nServer = file:///srv/repo\n";
        let found = mirrors(conf);
        assert_eq!(
            found.servers,
            [Endpoint {
                host: "aurcache".to_string(),
                port: 8081
            }]
        );
        assert_eq!(found.includes, ["/etc/pacman.d/mirrorlist"]);

        let list = "## Germany\nServer = https://mirror.example.de/archlinux/$repo/os/$arch\n\
                    #Server = http://commented.example/\nCacheServer = http://flexo.lan:7878/$repo/os/$arch\n";
        assert_eq!(
            mirrors(list).servers,
            [
                Endpoint {
                    host: "mirror.example.de".to_string(),
                    port: 443
                },
                Endpoint {
                    host: "flexo.lan".to_string(),
                    port: 7878
                },
            ]
        );
    }

    /// A worker without the policy builds anyway, unless it requires it.
    #[test]
    fn only_a_required_policy_that_cannot_be_applied_declines_builds() {
        let cause = || Cause::NftMissing("sudo: nft: command not found".to_string());
        assert_eq!(status_without(Mode::Off, cause()), Status::Off);
        assert_eq!(
            status_without(Mode::Auto, cause()),
            Status::Unprotected(cause())
        );
        assert_eq!(
            status_without(Mode::Required, cause()),
            Status::Declining(cause())
        );
    }

    /// A table that cannot be removed would refuse builds their repository,
    /// so the worker takes none rather than say they run without the policy.
    /// An `nft` that cannot reach nftables made no table to remove.
    #[test]
    fn a_table_that_cannot_be_removed_declines_builds() {
        let cause = || Cause::NoCgroup;
        for unreachable in [
            NftError::NoSudo("sudo: No such file or directory".to_string()),
            NftError::Missing("sudo: nft: command not found".to_string()),
            NftError::Denied("sudo: a password is required".to_string()),
            NftError::SetuidIgnored("sudo: effective uid is not 0".to_string()),
            NftError::Unsupported("Protocol not supported".to_string()),
        ] {
            assert_eq!(
                after_removal(&table(), cause(), Err(unreachable)),
                Status::Unprotected(cause())
            );
        }
        assert_eq!(
            after_removal(&table(), cause(), Ok(())),
            Status::Unprotected(cause())
        );
        let failed = NftError::Failed("Error: Could not process rule".to_string());
        assert_eq!(
            after_removal(&table(), cause(), Err(failed.clone())),
            Status::Declining(Cause::TableNotRemoved {
                table: table().name().to_string(),
                error: failed.to_string(),
            })
        );
    }

    /// A worker in `state`, with no cgroups and no server.
    fn network(mode: Mode, state: State) -> BuildNetwork {
        BuildNetwork {
            mode,
            table: table(),
            cgroups: None,
            server: ServerHosts::default(),
            state: Arc::new(tokio::sync::Mutex::new(state)),
            is_old_server_warned: AtomicBool::new(false),
        }
    }

    /// The warning about an old server comes once per run.
    #[test]
    fn an_old_server_is_warned_about_once() {
        let net = network(Mode::Required, State::new(Status::Enforced));
        assert_eq!(net.old_server_warning(), Some(OLD_SERVER_WARNING));
        assert_eq!(net.old_server_warning(), None);
    }

    /// One build at a time claims the report of a status, until a report
    /// goes through, and again once the status changes.
    #[tokio::test]
    async fn a_status_is_reported_once_per_change() {
        let net = network(Mode::Auto, State::new(Status::Unprotected(Cause::NoCgroup)));
        let opened = net
            .open(
                1,
                None,
                Inputs {
                    allow: Vec::new(),
                    pacman_conf: PathBuf::new(),
                    mirrorlist: None,
                    local_network: LocalNetwork::Refused,
                },
            )
            .await
            .unwrap();
        assert!(matches!(opened, Opened::Unprotected(Cause::NoCgroup)));
        assert_eq!(net.claim_report(&Cause::NoCgroup).await, Claim::Claimed);
        // A build that opens while the report is on its way does not send it.
        assert_eq!(net.claim_report(&Cause::NoCgroup).await, Claim::Taken);
        // A report that failed leaves it to the next build.
        net.release_report(&Cause::NoCgroup).await;
        assert_eq!(net.claim_report(&Cause::NoCgroup).await, Claim::Claimed);
        assert_eq!(net.claim_report(&Cause::NoCgroup).await, Claim::Taken);
        // A claim on another cause than the status's is not one.
        let removed = Cause::TableRemoved(table().name().to_string());
        assert_eq!(net.claim_report(&removed).await, Claim::Taken);
        net.release_report(&removed).await;
        let mut state = net.state.lock().await;
        assert!(state.is_reported);
        state.record(State::new(Status::Unprotected(Cause::NoCgroup)));
        assert!(state.is_reported);
        state.record(State::new(Status::Unprotected(removed.clone())));
        assert!(!state.is_reported);
        state.record(State::new(Status::Enforced));
        assert_eq!(*state, State::new(Status::Enforced));
    }

    /// A transient cause whose text changes from one attempt to the next is
    /// the same cause: it is not said, nor reported, again.
    #[test]
    fn a_cause_is_recorded_by_its_kind() {
        let unresolved = |e: &str| Status::Unprotected(Cause::ServerUnresolved(e.to_string()));
        let mut state = State::new(unresolved("aurcache.lan: timed out"));
        state.is_reported = true;
        state.record(State::new(unresolved("aurcache.lan: no address")));
        assert!(state.is_reported);
        assert_eq!(state.status, unresolved("aurcache.lan: timed out"));
        state.record(State::new(Status::Unprotected(Cause::LinksUnreadable(
            String::new(),
        ))));
        assert!(!state.is_reported);
        state.record(State::new(Status::Declining(Cause::LinksUnreadable(
            "other".to_string(),
        ))));
        assert!(matches!(state.status, Status::Declining(_)));
    }

    /// A worker that could not remove its table refuses every build with
    /// that, and its fix.
    #[tokio::test]
    async fn a_table_left_in_place_declines_builds() {
        let stuck = Cause::TableNotRemoved {
            table: table().name().to_string(),
            error: "nft: Error: Could not process rule".to_string(),
        };
        let net = network(Mode::Auto, State::new(Status::Declining(stuck.clone())));
        assert_eq!(net.declining_reason().await, Some(stuck.refusal()));
        let inputs = Inputs {
            allow: Vec::new(),
            pacman_conf: PathBuf::new(),
            mirrorlist: None,
            local_network: LocalNetwork::Refused,
        };
        let Err(e) = net.open(1, None, inputs).await else {
            panic!("a build ran on a worker that declines builds");
        };
        assert_eq!(e.to_string(), stuck.refusal());
        assert!(e.to_string().contains(stuck.fix()));
    }

    #[test]
    fn a_refusal_says_how_to_allow_it() {
        let refusal = Refusal {
            addr: ip("192.168.1.9"),
            protocol: "tcp".to_string(),
            port: 3632,
            is_worker_protocol: false,
        };
        assert_eq!(
            explain(&refusal),
            "192.168.1.9:3632/tcp: a local address; if the build needs it, the \
             worker's WORKER_BUILD_ALLOW can allow it (host:port)"
        );
    }

    /// The allowlist comes before the refusal of the worker protocol, so
    /// allowing it would open it: its refusal says that builds never reach
    /// it instead.
    #[test]
    fn a_refused_worker_protocol_is_not_offered_the_allowlist() {
        let refusal = Refusal {
            addr: ip("192.168.1.2"),
            protocol: "tcp".to_string(),
            port: 8083,
            is_worker_protocol: true,
        };
        assert_eq!(
            explain(&refusal),
            "192.168.1.2:8083/tcp: the server's worker protocol, which builds never reach"
        );
    }
}
