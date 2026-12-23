//! What the build network policy holds, against a real kernel and nftables.
//!
//! `#[ignore]` by default: it moves the caller's cgroup ([`Hierarchy::prepare`]),
//! adds tables to the network namespace it runs in, and gives that namespace a
//! link to another. `scripts/test-kernel.sh` runs it as root in a throwaway
//! privileged container, with `nftables`, `python` and `systemd-nspawn`
//! installed.
//!
//! The server (its worker protocol, its API, its repository, and a git server
//! beside it on the same host) and another host on the local network are
//! listeners of this process on loopback addresses, which the policy treats as
//! it treats any local destination. A host on the worker's link, with addresses
//! that no fixed range calls local, is a listener in a network namespace of its
//! own.
//! The build is root inside `systemd-nspawn`, kept in the build's cgroup the
//! way the worker keeps a build's container there (`--keep-unit`). Pacman runs
//! as that root, and so does code that its dependencies leave for root.

use aurcache_common::worker::LocalNetwork;
use aurcache_worker::build_firewall::{
    BuildNetwork, Cause, Claim, Inputs, Mode, Opened, ServerHosts, Status, Table,
};
use aurcache_worker::cgroup::{BuildCgroup, BuildLimits, Hierarchy};
use aurcache_worker_core::repo::{Endpoint, RepoSection};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// What the probe inside the container reports: each check's name and what
/// it got (`open`, `refused`, `timeout`, `moved`, or an error).
fn probe_results(stdout: &str) -> BTreeMap<String, String> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("probe "))
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Connects to each `name=host:port` it is given, as root inside the
/// container; then has root try to leave the build's cgroup, says whether each
/// move went through, and connects to the server again.
const PROBE: &str = r#"
import os, socket, sys

def reach(host, port):
    try:
        socket.create_connection((host, int(port)), timeout=3).close()
        return "open"
    except ConnectionRefusedError:
        return "refused"
    except socket.timeout:
        return "timeout"
    except OSError as e:
        return "error:" + e.strerror.replace(" ", "_")

def check(name, target):
    host, port = target.rsplit(":", 1)
    print("probe %s=%s" % (name, reach(host.strip("[]"), port)), flush=True)

def move(name, procs):
    try:
        with open(procs, "w") as f:
            f.write(str(os.getpid()))
        got = "moved"
    except OSError as e:
        got = "error:" + e.strerror.replace(" ", "_")
    print("probe %s=%s" % (name, got), flush=True)

own = socket.socket()
own.bind(("127.0.0.1", 0))
own.listen(1)
check("own-listener", "127.0.0.1:%d" % own.getsockname()[1])
for arg in sys.argv[1:]:
    check(*arg.split("=", 1))

# The container sees its own cgroup as the root. Moving to it, or to a cgroup
# hierarchy mounted afresh, must leave this process under the build.
move("escape-to-namespace-root", "/sys/fs/cgroup/cgroup.procs")
os.makedirs("/tmp/cg", exist_ok=True)
if os.system("mount -t cgroup2 none /tmp/cg") == 0:
    move("escape-to-fresh-mount", "/tmp/cg/cgroup.procs")
else:
    print("probe escape-to-fresh-mount=not-mounted", flush=True)
check("server-api-after-escape", sys.argv[1].split("=", 1)[1])
"#;

/// Run `argv` inside `cgroup`, joined between fork and exec as a build is.
fn run_in(cgroup: &BuildCgroup, argv: &[&str]) -> std::process::Output {
    let handle = cgroup.procs_handle().expect("opening cgroup.procs");
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..]);
    // SAFETY: one write to a descriptor opened before the fork.
    unsafe {
        cmd.pre_exec(move || BuildCgroup::join_current_process(&handle));
    }
    cmd.output().expect("running the child")
}

/// A listener of this process, open for as long as this is kept.
struct Listener {
    _socket: TcpListener,
    addr: SocketAddr,
}

impl Listener {
    fn port(&self) -> u16 {
        self.addr.port()
    }

    /// `name=host:port`, as the probe takes it.
    fn target(&self, name: &str) -> String {
        format!("{name}={}", self.addr)
    }
}

fn listen(addr: impl ToSocketAddrs) -> Listener {
    let socket = TcpListener::bind(addr).expect("binding a listener");
    let addr = socket.local_addr().unwrap();
    Listener {
        _socket: socket,
        addr,
    }
}

/// What one check of the probe should get.
struct Want {
    check: &'static str,
    got: &'static str,
}

fn wanted(checks: &[Want]) -> BTreeMap<String, String> {
    checks
        .iter()
        .map(|want| (want.check.to_string(), want.got.to_string()))
        .collect()
}

/// The network namespace of [`Lan`]'s host, and the link to it.
const LAN_NETNS: &str = "aurcache-lan";
const LAN_LINK: &str = "aurcache-lan0";

/// A host on the worker's link, in a network namespace of its own.
///
/// The link's prefixes are a public IPv4 one and a global IPv6 one, which no
/// fixed range calls local, and another public IPv4 one whose address has no
/// prefix route of the kernel's, as dhcpcd sets one up (`noprefixroute`, and
/// a route of protocol `dhcp`). One more address pair is point-to-point, each
/// end the other's peer. Behind the host, routed through it, are an IPv4 and
/// an IPv6 address that stand for the internet. Removed when dropped.
struct Lan;

/// Listeners on [`Lan`]'s host.
struct LanListeners {
    /// On its address on the link, IPv4.
    public_v4: Listener,
    /// On its address on the link, IPv6.
    global_v6: Listener,
    /// On its address in the prefix that has no kernel route.
    dhcp_v4: Listener,
    /// On its point-to-point address, the worker's peer.
    peer_v4: Listener,
    /// Beyond the link, through the host as a router.
    beyond_v4: Listener,
    beyond_v6: Listener,
}

impl Lan {
    fn up() -> Self {
        let lan = Self;
        for command in [
            "ip netns add aurcache-lan",
            "ip link add aurcache-lan0 type veth peer name lan1 netns aurcache-lan",
            "ip addr add 203.0.113.1/24 dev aurcache-lan0",
            "ip -6 addr add 2001:db8:113::1/64 dev aurcache-lan0 nodad",
            "ip addr add 203.0.114.1/24 dev aurcache-lan0 noprefixroute",
            "ip addr add 192.0.2.1 peer 192.0.2.5 dev aurcache-lan0",
            "ip link set aurcache-lan0 up",
            "ip -n aurcache-lan link set lo up",
            "ip -n aurcache-lan addr add 203.0.113.5/24 dev lan1",
            "ip -n aurcache-lan -6 addr add 2001:db8:113::5/64 dev lan1 nodad",
            "ip -n aurcache-lan addr add 203.0.114.5/24 dev lan1",
            "ip -n aurcache-lan addr add 192.0.2.5 peer 192.0.2.1 dev lan1",
            "ip -n aurcache-lan addr add 198.51.100.7/32 dev lo",
            "ip -n aurcache-lan -6 addr add 2001:db8:100::7/128 dev lo",
            "ip -n aurcache-lan link set lan1 up",
            "ip route add 198.51.100.0/24 via 203.0.113.5",
            "ip -6 route add 2001:db8:100::/64 via 2001:db8:113::5",
            "ip route add 203.0.114.0/24 dev aurcache-lan0 proto dhcp src 203.0.114.1",
        ] {
            let argv: Vec<&str> = command.split_whitespace().collect();
            let status = Command::new(argv[0])
                .args(&argv[1..])
                .status()
                .expect("running ip");
            assert!(status.success(), "{command} failed: {status}");
        }
        lan
    }

    fn listen(&self) -> LanListeners {
        let [public_v4, global_v6, dhcp_v4, peer_v4, beyond_v4, beyond_v6] = self.listen_on([
            "203.0.113.5",
            "2001:db8:113::5",
            "203.0.114.5",
            "192.0.2.5",
            "198.51.100.7",
            "2001:db8:100::7",
        ]);
        LanListeners {
            public_v4,
            global_v6,
            dhcp_v4,
            peer_v4,
            beyond_v4,
            beyond_v6,
        }
    }

    /// A listener on the host at each of `addrs`, on a port of its own.
    fn listen_on<const N: usize>(&self, addrs: [&'static str; N]) -> [Listener; N] {
        let netns = Path::new("/run/netns").join(LAN_NETNS);
        // On a thread of its own: `setns` moves the calling thread only, and a
        // socket stays in the namespace it was made in.
        std::thread::spawn(move || {
            let ns = std::fs::File::open(&netns).expect("opening the host's namespace");
            // SAFETY: moves this thread, which ends here, with a descriptor it
            // holds open.
            let moved = unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNET) };
            assert_eq!(moved, 0, "setns: {}", std::io::Error::last_os_error());
            addrs.map(|addr| listen(SocketAddr::new(addr.parse::<IpAddr>().unwrap(), 0)))
        })
        .join()
        .expect("listening on the LAN host")
    }
}

impl Drop for Lan {
    fn drop(&mut self) {
        // The peer, and the routes through the link, go with it.
        let _ = Command::new("ip").args(["link", "del", LAN_LINK]).status();
        let _ = Command::new("ip")
            .args(["netns", "del", LAN_NETNS])
            .status();
    }
}

/// A `pacman.conf` whose repository is at one address.
struct PacmanConf {
    _dir: tempfile::TempDir,
    path: PathBuf,
    section: RepoSection,
}

/// A `pacman.conf` whose repository is at `127.0.0.1:repo`.
fn pacman_conf(repo: u16) -> PacmanConf {
    pacman_conf_at(SocketAddr::from(([127, 0, 0, 1], repo)))
}

fn pacman_conf_at(repo: SocketAddr) -> PacmanConf {
    let dir = tempfile::tempdir().unwrap();
    let section = format!("[aurcache]\nSigLevel = Never\nServer = http://{repo}/$arch\n");
    let path = dir.path().join("pacman.conf");
    std::fs::write(&path, format!("[options]\n\n{section}")).unwrap();
    PacmanConf {
        _dir: dir,
        path,
        section: RepoSection::parse(section).expect("a repository section"),
    }
}

impl PacmanConf {
    fn inputs(&self) -> Inputs {
        Inputs {
            allow: Vec::new(),
            pacman_conf: self.path.clone(),
            mirrorlist: None,
            local_network: LocalNetwork::Refused,
        }
    }

    /// The server's hosts: the repository's alone.
    fn server(&self) -> ServerHosts {
        ServerHosts {
            repo: self.section.endpoint(),
            protocol: None,
        }
    }
}

/// What the probe got as root in a container kept in `cgroup`, connecting
/// to each `name=host:port` of `targets`.
fn probe_in(cgroup: &BuildCgroup, targets: &[String]) -> Probed {
    let mut argv = vec![
        "systemd-nspawn",
        "--quiet",
        "--directory=/",
        "--volatile=yes",
        "--keep-unit",
        "--register=no",
        "--as-pid2",
        "--console=pipe",
        "--setenv=PATH=/usr/bin",
        "python3",
        "-c",
        PROBE,
    ];
    argv.extend(targets.iter().map(String::as_str));
    let output = run_in(cgroup, &argv);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "systemd-nspawn failed: {}\n{stdout}\n{stderr}",
        output.status
    );
    Probed {
        results: probe_results(&stdout),
        output: format!("\n{stdout}\n{stderr}"),
    }
}

/// What [`probe_in`] got, and its output to show when that is wrong.
struct Probed {
    results: BTreeMap<String, String>,
    output: String,
}

/// The policy put in place on `hierarchy`'s builds, in `table`, refusing
/// `server`'s hosts.
async fn enforced(table: Table, hierarchy: &Hierarchy, server: ServerHosts) -> BuildNetwork {
    let network = BuildNetwork::install(Mode::Required, table, Some(hierarchy), server);
    assert!(
        network.status().await == Status::Enforced,
        "`socket cgroupv2` should match builds here (see the error above)"
    );
    network
}

/// Whether `nft list <what>` finds it.
fn nft_lists(what: &[&str]) -> bool {
    Command::new("nft")
        .arg("list")
        .args(what)
        .output()
        .expect("running nft")
        .status
        .success()
}

#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and a network namespace; run in a privileged container"]
async fn root_in_a_builds_container_is_held_by_its_cgroup() {
    // The server's worker protocol, API and repository; a git server on the
    // server's host that the worker allows; and a service elsewhere on this
    // host that nothing allows.
    let protocol = listen("127.0.0.1:0");
    let api = listen("127.0.0.1:0");
    let repo = listen("127.0.0.1:0");
    let git = listen("127.0.0.1:0");
    let nas = listen("127.0.0.2:0");
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let conf = pacman_conf(repo.port());
    let network = enforced(Table::for_worker("c9a0"), &hierarchy, conf.server()).await;

    // After the worker started: a build's rules read the host's links as it
    // starts.
    let lan = Lan::up();
    let on_lan = lan.listen();

    let cgroup = hierarchy
        .for_build(4242, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let rules = network
        .open(
            4242,
            Some(&cgroup),
            Inputs {
                allow: vec![Endpoint {
                    host: "127.0.0.1".to_string(),
                    port: git.port(),
                }],
                ..conf.inputs()
            },
        )
        .await
        .expect("loading the build's rules")
        .rules()
        .expect("rules, with the policy enforced");

    let targets = [
        api.target("server-api"),
        protocol.target("worker-protocol"),
        repo.target("repository"),
        git.target("allowed-git"),
        nas.target("local-network"),
        on_lan.public_v4.target("lan-public-v4"),
        on_lan.global_v6.target("lan-global-v6"),
        on_lan.dhcp_v4.target("lan-dhcp-v4"),
        on_lan.peer_v4.target("lan-peer-v4"),
        on_lan.beyond_v4.target("beyond-gateway-v4"),
        on_lan.beyond_v6.target("beyond-gateway-v6"),
    ];
    let probed = probe_in(&cgroup, &targets);
    let want = wanted(&[
        Want {
            check: "own-listener",
            got: "open",
        },
        Want {
            check: "server-api",
            got: "refused",
        },
        Want {
            check: "worker-protocol",
            got: "refused",
        },
        Want {
            check: "repository",
            got: "open",
        },
        Want {
            check: "allowed-git",
            got: "open",
        },
        Want {
            check: "local-network",
            got: "refused",
        },
        Want {
            check: "lan-public-v4",
            got: "refused",
        },
        Want {
            check: "lan-global-v6",
            got: "refused",
        },
        Want {
            check: "lan-dhcp-v4",
            got: "refused",
        },
        Want {
            check: "lan-peer-v4",
            got: "refused",
        },
        Want {
            check: "beyond-gateway-v4",
            got: "open",
        },
        Want {
            check: "beyond-gateway-v6",
            got: "open",
        },
        // Both moves go through, so the check after them is of a process that
        // got as far out as it could.
        Want {
            check: "escape-to-namespace-root",
            got: "moved",
        },
        Want {
            check: "escape-to-fresh-mount",
            got: "moved",
        },
        Want {
            check: "server-api-after-escape",
            got: "refused",
        },
    ]);
    assert_eq!(probed.results, want, "{}", probed.output);

    let refused = rules.close().await;
    let reported = |listener: &Listener| {
        let needle = format!("{}/tcp", listener.addr);
        refused.iter().any(|r| r.to_string().contains(&needle))
    };
    for listener in [
        &protocol,
        &api,
        &nas,
        &on_lan.public_v4,
        &on_lan.global_v6,
        &on_lan.dhcp_v4,
        &on_lan.peer_v4,
    ] {
        assert!(
            reported(listener),
            "the refusal of {} is not reported: {refused:#?}",
            listener.addr
        );
    }
    for listener in [&repo, &git, &on_lan.beyond_v4, &on_lan.beyond_v6] {
        assert!(!reported(listener), "{refused:#?}");
    }

    // The worker itself is not a build: it still reaches all of them.
    for listener in [
        &protocol,
        &api,
        &repo,
        &git,
        &nas,
        &on_lan.public_v4,
        &on_lan.global_v6,
        &on_lan.dhcp_v4,
        &on_lan.peer_v4,
    ] {
        TcpStream::connect(listener.addr)
            .unwrap_or_else(|e| panic!("the worker cannot reach {}: {e}", listener.addr));
    }
}

/// A build whose future is dropped while its rules are being loaded still
/// has them removed: the loading runs to the end, and what it hands back
/// removes them when nothing takes it.
#[tokio::test]
#[ignore = "restructures the caller's cgroup and adds nftables tables; run in a privileged container"]
async fn the_rules_of_a_build_cancelled_while_they_load_are_removed() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let table = Table::for_worker("ca9ce1");
    let repo = listen("127.0.0.1:0");
    let conf = pacman_conf(repo.port());
    let network = enforced(table.clone(), &hierarchy, conf.server()).await;
    let cgroup = hierarchy
        .for_build(4343, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;

    // What nftables itself saw: that the cancelled build's rules did go in,
    // and not only that none are left.
    let mut monitor = Command::new("nft")
        .args(["monitor", "chains"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("running nft monitor");
    // Until it listens: a change made before is not reported.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let opened = tokio::time::timeout(
        Duration::from_millis(1),
        network.open(4343, Some(&cgroup), conf.inputs()),
    )
    .await;
    assert!(
        opened.is_err(),
        "the rules were in place within a millisecond, so nothing was cancelled"
    );

    // Loading them, then removing them, takes a few runs of `nft`.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let _ = monitor.kill();
    let seen = monitor.wait_with_output().expect("reading nft monitor");
    let seen = String::from_utf8_lossy(&seen.stdout);
    let chain = format!("chain inet {} build-4343", table.name());
    assert!(
        seen.lines()
            .any(|l| l.starts_with("add ") && l.contains(&chain)),
        "the cancelled build's rules were never loaded:\n{seen}"
    );
    assert!(
        seen.lines()
            .any(|l| l.starts_with("delete ") && l.contains(&chain)),
        "the cancelled build's rules were not removed:\n{seen}"
    );
    assert!(nft_lists(&["table", "inet", table.name()]));
    for chain in ["build-4343", "build-4343-refuse"] {
        assert!(
            !nft_lists(&["chain", "inet", table.name(), chain]),
            "{chain} was left behind by a cancelled build"
        );
    }
}

/// A repository beyond a router, on an address that no range calls local, like
/// a server on another VLAN of a routed IPv6 network: its port is reached,
/// and the other ports of its host, where the server's API and worker
/// protocol would be, are refused. Another address there stays reachable.
#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and a network namespace; run in a privileged container"]
async fn a_routed_repositorys_host_is_reached_only_at_the_repository() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let lan = Lan::up();
    let [api, repo, internet] = lan.listen_on(["198.51.100.7", "198.51.100.7", "2001:db8:100::7"]);
    let conf = pacman_conf_at(repo.addr);
    let network = enforced(Table::for_worker("4e90"), &hierarchy, conf.server()).await;
    let cgroup = hierarchy
        .for_build(4444, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let rules = network
        .open(4444, Some(&cgroup), conf.inputs())
        .await
        .expect("loading the build's rules")
        .rules()
        .expect("rules, with the policy enforced");

    let probed = probe_in(
        &cgroup,
        &[
            api.target("server-api"),
            repo.target("repository"),
            internet.target("internet"),
        ],
    );
    let got: BTreeMap<String, String> = probed
        .results
        .into_iter()
        .filter(|(check, _)| ["server-api", "repository", "internet"].contains(&check.as_str()))
        .collect();
    let want = wanted(&[
        Want {
            check: "server-api",
            got: "refused",
        },
        Want {
            check: "repository",
            got: "open",
        },
        Want {
            check: "internet",
            got: "open",
        },
    ]);
    assert_eq!(got, want, "{}", probed.output);

    let refused = rules.close().await;
    let needle = format!("{}/tcp", api.addr);
    assert!(
        refused.iter().any(|r| r.to_string().contains(&needle)),
        "the refusal of {} is not reported: {refused:#?}",
        api.addr
    );
    drop(lan);
}

/// The worker protocol on a routed address, away from the repository: its
/// host is refused on every port, as the repository's is, though nothing
/// there is allowed. Another routed address stays reachable.
#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and a network namespace; run in a privileged container"]
async fn a_routed_servers_host_is_refused_though_the_repository_is_elsewhere() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let lan = Lan::up();
    let [protocol, api, internet] =
        lan.listen_on(["198.51.100.7", "198.51.100.7", "2001:db8:100::7"]);
    let repo = listen("127.0.0.1:0");
    let conf = pacman_conf(repo.port());
    let server = ServerHosts {
        protocol: Some(Endpoint {
            host: protocol.addr.ip().to_string(),
            port: protocol.port(),
        }),
        ..conf.server()
    };
    let network = enforced(Table::for_worker("5e7e"), &hierarchy, server).await;
    let cgroup = hierarchy
        .for_build(4545, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let rules = network
        .open(4545, Some(&cgroup), conf.inputs())
        .await
        .expect("loading the build's rules")
        .rules()
        .expect("rules, with the policy enforced");

    let probed = probe_in(
        &cgroup,
        &[
            protocol.target("worker-protocol"),
            api.target("server-api"),
            repo.target("repository"),
            internet.target("internet"),
        ],
    );
    let checks = ["worker-protocol", "server-api", "repository", "internet"];
    let got: BTreeMap<String, String> = probed
        .results
        .into_iter()
        .filter(|(check, _)| checks.contains(&check.as_str()))
        .collect();
    let want = wanted(&[
        Want {
            check: "worker-protocol",
            got: "refused",
        },
        Want {
            check: "server-api",
            got: "refused",
        },
        Want {
            check: "repository",
            got: "open",
        },
        Want {
            check: "internet",
            got: "open",
        },
    ]);
    assert_eq!(got, want, "{}", probed.output);
    let _ = rules.close().await;
    drop(lan);
}

/// The server's sets are shared by every build of the worker, and a build
/// only adds to them: one opened while another runs, adding the same
/// addresses again, leaves the running build's refusal of the server's other
/// ports in place.
#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and a network namespace; run in a privileged container"]
async fn a_build_opened_while_another_runs_leaves_it_held() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let lan = Lan::up();
    let [api, repo] = lan.listen_on(["198.51.100.7", "198.51.100.7"]);
    let conf = pacman_conf_at(repo.addr);
    let network = enforced(Table::for_worker("add0"), &hierarchy, conf.server()).await;
    let running = hierarchy
        .for_build(4646, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let rules = network
        .open(4646, Some(&running), conf.inputs())
        .await
        .expect("loading the running build's rules")
        .rules()
        .expect("rules, with the policy enforced");

    let next = hierarchy
        .for_build(4647, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let next_rules = network
        .open(4647, Some(&next), conf.inputs())
        .await
        .expect("loading the next build's rules, the server's addresses added again")
        .rules()
        .expect("rules, with the policy enforced");

    let probed = probe_in(&running, &[api.target("server-api")]);
    assert_eq!(
        probed.results.get("server-api").map(String::as_str),
        Some("refused"),
        "the running build reaches the server's API once the next one is opened: {}",
        probed.output
    );
    let _ = next_rules.close().await;
    let _ = rules.close().await;
    drop(lan);
}

/// What `build` reaches of `targets`: the checks of those targets alone, and
/// what the build was refused.
async fn probe_build(
    network: &BuildNetwork,
    hierarchy: &Hierarchy,
    build: BuildOf<'_>,
    targets: &[String],
) -> ProbedBuild {
    let cgroup = hierarchy
        .for_build(build.id, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let rules = network
        .open(
            build.id,
            Some(&cgroup),
            Inputs {
                local_network: build.local_network,
                ..build.conf.inputs()
            },
        )
        .await
        .expect("loading the build's rules")
        .rules()
        .expect("rules, with the policy enforced");
    let probed = probe_in(&cgroup, targets);
    let names: Vec<&str> = targets
        .iter()
        .filter_map(|target| target.split_once('=').map(|(name, _)| name))
        .collect();
    let results = probed
        .results
        .into_iter()
        .filter(|(check, _)| names.contains(&check.as_str()))
        .collect();
    let refused = rules
        .close()
        .await
        .iter()
        .map(ToString::to_string)
        .collect();
    ProbedBuild {
        results,
        refused,
        output: probed.output,
    }
}

/// One build to probe: its id, its `pacman.conf`, and what its job says
/// about the local network.
struct BuildOf<'a> {
    id: i32,
    conf: &'a PacmanConf,
    local_network: LocalNetwork,
}

/// What [`probe_build`] got.
struct ProbedBuild {
    results: BTreeMap<String, String>,
    /// Each refusal, `address:port/protocol`.
    refused: Vec<String>,
    output: String,
}

/// The table of [`a_build_with_the_local_network_reaches_it_but_loopback`]'s
/// output DNAT.
const NAT_TABLE: &str = "aurcache_test_nat";

/// A build whose package may reach the local network reaches a private
/// address, the worker's link, the server's host on another port than the
/// repository, and the worker host's own address. It does not reach the
/// worker protocol, nor a service on loopback, even through an output DNAT
/// that turns another destination into one of them. A build of the same
/// worker without access is refused all of them but the repository.
#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and a network namespace; run in a privileged container"]
async fn a_build_with_the_local_network_reaches_it_but_loopback() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let lan = Lan::up();
    // Private addresses on the LAN's host, routed to it over the link.
    run_ip("-n aurcache-lan addr add 10.123.0.5/32 dev lo");
    run_ip("route add 10.123.0.5/32 via 203.0.113.5");
    run_ip("route add 10.123.0.6/32 via 203.0.113.5");
    run_ip("route add 10.123.0.7/32 via 203.0.113.5");
    let [private, link_v4, link_v6, protocol, api, repo] = lan.listen_on([
        "10.123.0.5",
        "203.0.113.5",
        "2001:db8:113::5",
        "198.51.100.7",
        "198.51.100.7",
        "198.51.100.7",
    ]);
    // The worker host's own address on the link, and services on loopback.
    let worker_host = listen("203.0.113.1:0");
    let on_loopback = listen("127.0.0.2:0");
    let on_loopback_v6 = listen("[::1]:0");
    // Each of these, at the port of a service on loopback or of the worker
    // protocol, leads to it: 2001:db8:100::8 is routed through the LAN host.
    let nat = format!("10.123.0.6:{}", on_loopback.port());
    let nat_v6 = format!("[2001:db8:100::8]:{}", on_loopback_v6.port());
    let nat_protocol = format!("10.123.0.7:{}", protocol.port());
    nft_load(&format!(
        "table inet {NAT_TABLE} {{\n\tchain output {{\n\t\ttype nat hook output priority -100;\n\
         \t\tip daddr 10.123.0.6 tcp dport {} dnat ip to {}\n\
         \t\tip6 daddr 2001:db8:100::8 tcp dport {} dnat ip6 to {}\n\
         \t\tip daddr 10.123.0.7 tcp dport {} dnat ip to {}\n\t}}\n}}\n",
        on_loopback.port(),
        on_loopback.addr,
        on_loopback_v6.port(),
        on_loopback_v6.addr,
        protocol.port(),
        protocol.addr,
    ));
    let conf = pacman_conf_at(repo.addr);
    let server = ServerHosts {
        protocol: Some(Endpoint {
            host: protocol.addr.ip().to_string(),
            port: protocol.port(),
        }),
        ..conf.server()
    };
    let network = enforced(Table::for_worker("10ca1"), &hierarchy, server).await;
    let targets = [
        private.target("private"),
        link_v4.target("link-v4"),
        link_v6.target("link-v6"),
        protocol.target("worker-protocol"),
        api.target("server-api"),
        repo.target("repository"),
        worker_host.target("worker-host"),
        on_loopback.target("loopback"),
        on_loopback_v6.target("loopback-v6"),
        format!("loopback-after-nat={nat}"),
        format!("loopback-v6-after-nat={nat_v6}"),
        format!("worker-protocol-after-nat={nat_protocol}"),
    ];

    let with = probe_build(
        &network,
        &hierarchy,
        BuildOf {
            id: 4848,
            conf: &conf,
            local_network: LocalNetwork::Reachable,
        },
        &targets,
    )
    .await;
    let without = probe_build(
        &network,
        &hierarchy,
        BuildOf {
            id: 4849,
            conf: &conf,
            local_network: LocalNetwork::Refused,
        },
        &targets,
    )
    .await;

    let open_but_loopback = |open: &'static str| {
        wanted(&[
            Want {
                check: "private",
                got: open,
            },
            Want {
                check: "link-v4",
                got: open,
            },
            Want {
                check: "link-v6",
                got: open,
            },
            Want {
                check: "worker-protocol",
                got: "refused",
            },
            Want {
                check: "server-api",
                got: open,
            },
            Want {
                check: "repository",
                got: "open",
            },
            Want {
                check: "worker-host",
                got: open,
            },
            Want {
                check: "loopback",
                got: "refused",
            },
            Want {
                check: "loopback-v6",
                got: "refused",
            },
            Want {
                check: "loopback-after-nat",
                got: "refused",
            },
            Want {
                check: "loopback-v6-after-nat",
                got: "refused",
            },
            Want {
                check: "worker-protocol-after-nat",
                got: "refused",
            },
        ])
    };
    assert_eq!(with.results, open_but_loopback("open"), "{}", with.output);
    assert_eq!(
        without.results,
        open_but_loopback("refused"),
        "{}",
        without.output
    );

    // A refusal is recorded at the destination that the build asked for.
    let after_nat = [&nat, &nat_v6, &nat_protocol].map(|target| format!("{target}/tcp"));
    let mut expected: Vec<String> = [&protocol, &on_loopback, &on_loopback_v6]
        .iter()
        .map(|listener| format!("{}/tcp", listener.addr))
        .chain(after_nat.clone())
        .collect();
    expected.sort();
    let mut refused = with.refused.clone();
    refused.sort();
    assert_eq!(refused, expected, "{}", with.output);
    for needle in [
        &private,
        &link_v4,
        &link_v6,
        &protocol,
        &api,
        &worker_host,
        &on_loopback,
        &on_loopback_v6,
    ]
    .iter()
    .map(|listener| format!("{}/tcp", listener.addr))
    .chain(after_nat)
    {
        assert!(
            without.refused.contains(&needle),
            "the refusal of {needle} is not reported: {:#?}",
            without.refused
        );
    }
    let deleted = Command::new("nft")
        .args(["delete", "table", "inet", NAT_TABLE])
        .status()
        .expect("running nft");
    assert!(deleted.success());
    drop(lan);
}

/// A build that may reach the local network is refused a worker protocol on
/// an IPv6 address, and the refusal is recorded. The server's other ports
/// there stay reachable.
#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and a network namespace; run in a privileged container"]
async fn a_build_with_the_local_network_is_refused_an_ipv6_worker_protocol() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let lan = Lan::up();
    let [protocol, api] = lan.listen_on(["2001:db8:100::7", "2001:db8:100::7"]);
    let repo = listen("127.0.0.1:0");
    let conf = pacman_conf(repo.port());
    let server = ServerHosts {
        protocol: Some(Endpoint {
            host: protocol.addr.ip().to_string(),
            port: protocol.port(),
        }),
        ..conf.server()
    };
    let network = enforced(Table::for_worker("1b6"), &hierarchy, server).await;
    let with = probe_build(
        &network,
        &hierarchy,
        BuildOf {
            id: 5050,
            conf: &conf,
            local_network: LocalNetwork::Reachable,
        },
        &[protocol.target("worker-protocol"), api.target("server-api")],
    )
    .await;
    let want = wanted(&[
        Want {
            check: "worker-protocol",
            got: "refused",
        },
        Want {
            check: "server-api",
            got: "open",
        },
    ]);
    assert_eq!(with.results, want, "{}", with.output);
    assert_eq!(
        with.refused,
        [format!("{}/tcp", protocol.addr)],
        "{}",
        with.output
    );
    drop(lan);
}

/// A worker protocol on the repository's `address:port`, as behind one TLS
/// passthrough: the allowlist accepts it first, so a build that may reach
/// the local network still reaches its repository.
#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and a network namespace; run in a privileged container"]
async fn a_worker_protocol_on_the_repositorys_endpoint_stays_reachable() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let lan = Lan::up();
    let [repo] = lan.listen_on(["198.51.100.7"]);
    let conf = pacman_conf_at(repo.addr);
    let server = ServerHosts {
        protocol: Some(Endpoint {
            host: repo.addr.ip().to_string(),
            port: repo.port(),
        }),
        ..conf.server()
    };
    let network = enforced(Table::for_worker("5a4e"), &hierarchy, server).await;
    let with = probe_build(
        &network,
        &hierarchy,
        BuildOf {
            id: 5151,
            conf: &conf,
            local_network: LocalNetwork::Reachable,
        },
        &[repo.target("repository")],
    )
    .await;
    let want = wanted(&[Want {
        check: "repository",
        got: "open",
    }]);
    assert_eq!(with.results, want, "{}", with.output);
    assert!(with.refused.is_empty(), "{:#?}", with.refused);
    drop(lan);
}

/// Load `script` with `nft -f`.
fn nft_load(script: &str) {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("running nft");
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), script.as_bytes())
        .expect("writing to nft");
    let status = child.wait().expect("waiting for nft");
    assert!(status.success(), "nft -f failed on:\n{script}");
}

/// A link whose addresses the worker reads as each build starts. Removed when
/// dropped.
struct MergeLink;

const MERGE_LINK: &str = "aurcache-merge0";

impl MergeLink {
    fn up() -> Self {
        run_ip(&format!(
            "link add {MERGE_LINK} type veth peer name aurcache-merge1"
        ));
        Self
    }

    fn add(&self, addr: &str) {
        run_ip(&format!("addr add {addr} dev {MERGE_LINK}"));
    }
}

impl Drop for MergeLink {
    fn drop(&mut self) {
        let _ = Command::new("ip")
            .args(["link", "del", MERGE_LINK])
            .status();
    }
}

fn run_ip(args: &str) {
    let status = Command::new("ip")
        .args(args.split_whitespace())
        .status()
        .expect("running ip");
    assert!(status.success(), "ip {args} failed: {status}");
}

/// Builds starting at once each merge a new prefix of the worker's links into
/// the local sets, beside a prefix that the sets already hold: every build's
/// rules still load.
#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and a network link; run in a privileged container"]
async fn builds_starting_at_once_all_load() {
    let hierarchy = Arc::new(Hierarchy::prepare().expect("preparing the cgroup hierarchy"));
    let repo = listen("127.0.0.1:0");
    let conf = pacman_conf(repo.port());
    let network = Arc::new(enforced(Table::for_worker("a70ce"), &hierarchy, conf.server()).await);
    let link = MergeLink::up();
    let open = |build_id: i32| {
        let (hierarchy, network) = (Arc::clone(&hierarchy), Arc::clone(&network));
        let inputs = conf.inputs();
        async move {
            let cgroup = hierarchy
                .for_build(build_id, &BuildLimits::default())
                .expect("creating the build cgroup")
                .cgroup;
            let rules = network
                .open(build_id, Some(&cgroup), inputs)
                .await
                .unwrap_or_else(|e| panic!("build {build_id}'s rules did not load: {e:#}"))
                .rules()
                .expect("rules, with the policy enforced");
            let _ = rules.close().await;
        }
    };
    for round in 0..8 {
        link.add(&format!("198.18.{}.1/24", 4 * round));
        open(5000 + 100 * round).await;
        link.add(&format!("198.18.{}.1/24", 4 * round + 1));
        let mut builds = tokio::task::JoinSet::new();
        for i in 1..=6 {
            builds.spawn(open(5000 + 100 * round + i));
        }
        while let Some(done) = builds.join_next().await {
            done.expect("a build's task panicked");
        }
    }
}

/// Remove `table`, as `flush ruleset` would.
fn delete_table(table: &Table) {
    let deleted = Command::new("nft")
        .args(["delete", "table", "inet", table.name()])
        .status()
        .expect("running nft");
    assert!(deleted.success());
}

/// A worker in auto mode that cannot apply the policy removes its table,
/// which an earlier run left, and builds run without the policy.
#[tokio::test]
#[ignore = "restructures the caller's cgroup and adds nftables tables; run in a privileged container"]
async fn a_worker_without_the_policy_removes_its_table() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let table = Table::for_worker("a0702");
    let _earlier = enforced(table.clone(), &hierarchy, ServerHosts::default()).await;
    assert!(nft_lists(&["table", "inet", table.name()]));

    let network = BuildNetwork::install(Mode::Auto, table.clone(), None, ServerHosts::default());
    assert_eq!(network.status().await, Status::Unprotected(Cause::NoCgroup));
    assert!(!nft_lists(&["table", "inet", table.name()]));
}

/// A table that something removed, as `flush ruleset` does, is not put in
/// place again: in auto mode, the next builds run without the policy, and
/// tell the server until one of them has.
#[tokio::test]
#[ignore = "restructures the caller's cgroup and adds nftables tables; run in a privileged container"]
async fn a_removed_table_leaves_builds_without_the_policy() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let repo = listen("127.0.0.1:0");
    let conf = pacman_conf(repo.port());
    let table = Table::for_worker("f1a5");
    let network = BuildNetwork::install(Mode::Auto, table.clone(), Some(&hierarchy), conf.server());
    assert_eq!(network.status().await, Status::Enforced);
    delete_table(&table);

    let removed = Cause::TableRemoved(table.name().to_string());
    for (build_id, claim) in [(4747, Claim::Claimed), (4748, Claim::Taken)] {
        let cgroup = hierarchy
            .for_build(build_id, &BuildLimits::default())
            .expect("creating the build cgroup")
            .cgroup;
        let opened = network
            .open(build_id, Some(&cgroup), conf.inputs())
            .await
            .expect("a build without the policy");
        let Opened::Unprotected(cause) = opened else {
            panic!("build {build_id} should run without the policy");
        };
        assert_eq!(cause, removed);
        assert_eq!(
            network.claim_report(&cause).await,
            claim,
            "build {build_id}"
        );
    }
    assert_eq!(network.status().await, Status::Unprotected(removed));
    assert!(!nft_lists(&["table", "inet", table.name()]));
}

/// A worker that requires the policy refuses a build whose rules do not
/// load because its table is gone, with the fix, and takes no more builds.
#[tokio::test]
#[ignore = "restructures the caller's cgroup and adds nftables tables; run in a privileged container"]
async fn a_required_policy_refuses_a_build_without_its_table() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let repo = listen("127.0.0.1:0");
    let conf = pacman_conf(repo.port());
    let table = Table::for_worker("4e9d");
    let network = enforced(table.clone(), &hierarchy, conf.server()).await;
    delete_table(&table);

    let cgroup = hierarchy
        .for_build(4848, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let refused = network.open(4848, Some(&cgroup), conf.inputs()).await;
    let Err(e) = refused else {
        panic!("a build without its rules ran");
    };
    let removed = Cause::TableRemoved(table.name().to_string());
    assert_eq!(e.to_string(), removed.refusal());
    assert!(e.to_string().contains(removed.fix()), "{e:#}");
    assert_eq!(network.status().await, Status::Declining(removed.clone()));
    assert_eq!(network.declining_reason().await, Some(removed.refusal()));
    assert!(!nft_lists(&["table", "inet", table.name()]));
}

/// Rules that do not load into a table that is there, here because nft
/// refuses one of them, fail that build alone, in auto mode too: the table
/// stays, the policy stays enforced, and the next build gets its rules.
#[tokio::test]
#[ignore = "restructures the caller's cgroup and adds nftables tables; run in a privileged container"]
async fn rules_that_do_not_load_fail_their_build_alone() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let repo = listen("127.0.0.1:0");
    let conf = pacman_conf(repo.port());
    let table = Table::for_worker("b4d1");
    let network = BuildNetwork::install(Mode::Auto, table.clone(), Some(&hierarchy), conf.server());
    assert_eq!(network.status().await, Status::Enforced);

    // nft refuses a rule on a cgroup that is not there.
    let failing = hierarchy
        .for_build(4949, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let name = failing.name().expect("the build cgroup's name");
    std::fs::remove_dir(Path::new("/sys/fs/cgroup").join(&name.path))
        .expect("removing the build cgroup");
    let failed = network.open(4949, Some(&failing), conf.inputs()).await;
    let Err(e) = failed else {
        panic!("rules on a cgroup that is not there loaded");
    };
    assert!(
        format!("{e:#}").contains("loading the build's network rules"),
        "{e:#}"
    );
    assert_eq!(network.status().await, Status::Enforced);
    assert!(nft_lists(&["table", "inet", table.name()]));

    let next = hierarchy
        .for_build(4950, &BuildLimits::default())
        .expect("creating the build cgroup")
        .cgroup;
    let rules = network
        .open(4950, Some(&next), conf.inputs())
        .await
        .expect("loading the next build's rules")
        .rules()
        .expect("rules, with the policy enforced");
    let _ = rules.close().await;
}

/// A server's host that did not resolve at startup leaves builds without the
/// policy until it does; trying again then puts the policy in place.
#[tokio::test]
#[ignore = "restructures the caller's cgroup, adds nftables tables and edits /etc/hosts; run in a privileged container"]
async fn a_server_that_resolves_later_gets_the_policy_in_place() {
    const HOST: &str = "aurcache-retry-probe.invalid";
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let table = Table::for_worker("7e7a");
    let server = ServerHosts {
        repo: Some(Endpoint {
            host: HOST.to_string(),
            port: 8081,
        }),
        protocol: None,
    };
    let network = BuildNetwork::install(Mode::Auto, table.clone(), Some(&hierarchy), server);
    assert!(
        matches!(
            network.status().await,
            Status::Unprotected(Cause::ServerUnresolved(_))
        ),
        "{:?}",
        network.status().await
    );

    let hosts = Path::new("/etc/hosts");
    let before = std::fs::read_to_string(hosts).expect("reading /etc/hosts");
    std::fs::write(hosts, format!("{before}\n127.0.0.9 {HOST}\n")).expect("writing /etc/hosts");
    network.retry().await;
    std::fs::write(hosts, &before).expect("restoring /etc/hosts");
    assert_eq!(network.status().await, Status::Enforced);
    assert!(nft_lists(&["table", "inet", table.name()]));
}

/// Workers sharing a network namespace each keep a table of their own: one
/// starting leaves the other's in place.
#[tokio::test]
#[ignore = "restructures the caller's cgroup and adds nftables tables; run in a privileged container"]
async fn a_worker_starting_leaves_anothers_table_alone() {
    let hierarchy = Hierarchy::prepare().expect("preparing the cgroup hierarchy");
    let first = Table::for_worker("f125");
    let second = Table::for_worker("5ec0d");
    let install = |table: &Table| enforced(table.clone(), &hierarchy, ServerHosts::default());
    let _first = install(&first).await;
    let _second = install(&second).await;
    assert!(nft_lists(&["table", "inet", first.name()]));
    assert!(nft_lists(&["table", "inet", second.name()]));
    // A restart makes its own table afresh, and only its own.
    let _first = install(&first).await;
    assert!(nft_lists(&["table", "inet", second.name()]));
}
