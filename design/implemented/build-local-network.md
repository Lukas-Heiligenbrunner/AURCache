# Local network access for one package's builds

Status: **Implemented** for the chroot worker · Last updated: 2026-12-22

The chroot worker's build network policy (`design/implemented/build-network.md`)
refuses builds the local network: the private ranges, the worker host, and
every port of the server's hosts except the repository. Only
`WORKER_BUILD_ALLOW` opens exceptions, and it opens them for every build of
the worker.

A maintainer's own packages are often added from a git repository on the LAN,
for example a Gitea on the same NAS as AURCache, maybe at the same address and
port behind one reverse proxy. Their PKGBUILDs often fetch `source=()` files
from that same host. Under the policy those builds fail, and an install
upgraded from 0.6.0 must keep building them with no manual step.

## Threat model

- Packages from a git repository on the local network, and packages that
  fetch local sources, are the operator's own. They are unlikely to be
  compromised.
- The main risk is an AUR package that knows the network's topology and
  crafts its sources or code to reach a local service. Many local services
  (Ollama, the Docker API, Prometheus) have no authentication.

So the decision follows where the PKGBUILD comes from, not what the PKGBUILD
asks for: the PKGBUILD is the part that an attacker writes.

## The setting

`build_local_network` (`BUILD_LOCAL_NETWORK`), a build setting with three
values:

| Value | Builds may reach the local network |
|---|---|
| `auto` (default) | when the package comes from a git repository on the local network |
| `on` | always |
| `off` | never |

It is a package setting (`Scope::Package`) and resolves as the others do:
`Package -> Env -> Global -> Default`. It is set through the API like any
setting (`PATCH /package/<pkgbase>/settings/build_local_network`,
`PATCH /settings/build_local_network`), so through `aurcli raw`, and in the UI
on the package's **Build config** card and on the **Settings** page. Both
show a choice of the three values. On the package's card, the choice starts
with an option that inherits, for example `inherit (global: auto)`. It shows
while the package has no value of its own, so that picking the global value
saves it for the package. Picking it, or **Reset**, removes the package's
own value, so that the global value applies again.

Only `auto`, `on` and `off` are accepted. The API refuses any other value. A
value from the environment that is not one of them reads as the default, with
a warning, as for every setting. A client reads a value that it does not know,
from a newer server, as `auto`: the server applies the setting, not the
client.

## What `auto` means

`auto` is on for a package whose PKGBUILD comes from a git repository on the
local network as the server sees it, and off for everything else: AUR
packages, uploads, and git packages from public hosts.

A git repository is on the local network when:

- its URL is a `file://` URL or a local path: it is on the server itself;
- its host is an IP literal in a local range;
- or its host name resolves, and its addresses say that the host is local.

The local ranges are loopback, the private IPv4 ranges, link-local,
carrier-grade NAT's shared range (`100.64.0.0/10`, which Tailscale uses),
IPv6 unique local addresses, and the IPv4-mapped forms of these.

A host name is local when it resolves to no public IPv4 address, and to at
least one local address other than loopback. A name that resolves only to
loopback is local too: the git server is on the server's own host.

- A public IPv4 address makes the host remote, whatever its other addresses.
  A public host that adds a private or loopback record beside its public one
  is cloned through its public address, and must not count as local because
  of the other record.
- A global IPv6 address counts for neither side. A LAN host often has one
  beside its private IPv4 address, from the ISP's prefix, and must stay local.
- Loopback beside other addresses counts for neither side.

The cost is a third-party git server that is reachable only over public IPv6
and also publishes a private IPv4 record: it counts as local.

### Where the answer is recorded

The server records the answer in `packages.source_host` (`local` or
`remote`, null when not decided). Only git packages have one.

The server decides:

- when a package is added, after its source is fetched and parsed, before the
  rows are written;
- at each version check of a git package, after its source is fetched, even
  when its `.SRCINFO` cannot be read. The server decides again each time, as
  a git server can move onto or off the local network. A host that does not
  resolve leaves no answer.

A restore that writes a package's source clears the answer, which the next
version check gives again. Nothing else changes a package's source. A version
check writes its answer only while the row still has the source that it
decided for, so a restore during the check keeps the answer cleared.

Job creation reads the column. For a git package without an answer, the job
resolves the host itself, for at most 3 s, as the claim is already committed.
It does not store the answer. A host that does not resolve in time gives
`remote`.

The package API shows the answer (`ExtendedPackage::source_host`), and the
package's **Build config** card says what `auto` decided beside the setting,
for example `local repository: yes`, or `local repository: unknown` for a git
package whose host no check has resolved.

## Worker protocol

`JobDescriptor` gains one optional field within protocol 1:

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
pub local_network: Option<LocalNetwork>,

pub enum LocalNetwork { Reachable, #[serde(other)] Refused }
```

The server always sends it. A worker that does not know it ignores it. An
unknown value reads as `Refused`. A fixture of its own covers both values;
the existing fixtures are unchanged.

A job from a server older than 0.7.0 has none. With 0.6.0, the chroot worker
refused builds only the server's worker port, so their builds reached the
local network. The worker keeps that for such a job: it gets the rules of
`Reachable`, so the worker protocol and loopback stay refused,
`WORKER_BUILD_FIREWALL=required` included. Upgrades must work unattended and in any order, and a worker
upgraded before its server must not fail the builds that used the LAN. The
old server has no setting that could open it again.

The first such job of a worker's run logs a warning, with the fix: upgrade
the server. The build's log says why the build may reach the local network.

The field is an `Option` so that a worker can tell a server that knows the
setting from one that does not, and only name the setting to the first.

## The worker

For a build with `Reachable`, the build's own chain refuses the worker
protocol, then accepts every destination that is not loopback. Both rules
come right after the allowlist and before the rule that marks packets to the
worker host's addresses. That opens the private ranges, the worker's links,
the worker host's own addresses and the server's hosts on every port except
the worker protocol's. Loopback stays as it is: a build reaches only its own
listeners there. The baseline's refusals come after the jump to the build's
chain, so an accept there is final.

The worker protocol is refused at the endpoints that the worker dials: every
address of its host, at its port. The policy resolves them already, as it
refuses those hosts to builds without access. A build gets the endpoints that
startup resolved, which must succeed, and adds those that its own lookup
finds. So a lookup that fails for one build never opens the worker protocol.
A build never needs the worker
protocol, and its `/register` takes no client certificate. 0.6.0's worker
refused it to builds too. When the repository is on the same `address:port`,
as behind one TLS passthrough on 443, the allowlist accepts it first, so the
repository stays reachable, as for builds without access.

The refusal and the accept both match the destination before and after NAT
(`ct original ip daddr . ct original proto-dst` and `ip daddr . th dport` for
the worker protocol, `ct original ip daddr != 127.0.0.0/8 ip daddr !=
127.0.0.0/8` for loopback, and the same for IPv6). The chain is at the
filter priority, after the output hook's DNAT, so `ip daddr` is the
translated address. An output DNAT can thus change neither a refused
destination into an accepted one, nor an accepted destination into a
refused one.

A build with `Refused` gets the rules it gets now. A build without the field
gets the rules of `Reachable` (see above).

## Telling the operator

When a build without access is refused a destination that is neither
loopback nor the worker protocol, and the server sent the field, the build's
log adds one line after the list of refusals. The line names the setting,
gives the `aurcli` command that turns it on for the package, and the place in
the UI. It also says that a package that tries to reach the local network may
be probing it, and to turn the setting on only for a package that you trust,
such as one from your own repository: an AUR package that probes the network
gets the same line. A refused worker protocol says that builds never reach
it, as the allowlist would open it. A job without the
field gets no such line, as its server has no such setting.

A build with access says so in its log as it starts, so that a build that
reached something it should not have shows why.

## What this does not cover

- **Whoever controls the DNS of a git host that the operator added** can
  make `auto` on, by answering only local addresses at the moment when the
  server decides (DNS rebinding), and public ones the rest of the time. The
  server decides at each version check, so that person can keep it on. That
  person already writes the package's PKGBUILD.
- **Listeners of other builds.** A build with access reaches whatever another
  build of the same worker listens on at the worker host's addresses other
  than loopback.
- **A local service on loopback** stays refused, `on` included. Builds reach
  the worker host through its other addresses.
- **The Docker and Kubernetes workers** have no build network policy yet, so
  their builds reach the local network whatever the setting says.
- **A local mirror** of AUR or GitHub repositories (for example a Gitea or
  Forgejo pull mirror) counts as local, so its packages get access. The
  operator sets `off` for mirrored packages.
- **Code from the AUR dependencies of a trusted package.** Its build also
  runs a `makedepends` program, or a file that a dependency installs (one in
  `/etc/profile.d`, say), and that code reaches the local network too.
- **The worker protocol at another address.** It is refused only at the
  addresses that the worker dials. A build with access reaches it at any
  other address, such as a container's own address behind a port that
  Docker publishes on the worker's host.
- **AURCache's own API.** A build with access reaches the server's hosts on
  every port but the worker protocol's. Without OAuth, the API
  (`aurcache-api/src/auth.rs`) asks for no token, so code that such a build
  pulls in can change settings, for example turn `build_local_network` on
  globally. Authentication closes this.
- **A LAN git host known only by public addresses** counts as remote: an
  IPv6-only LAN with global addresses, or a NAS name with a public A record
  and hairpin NAT. Its packages lose access until the setting is `on`, and
  the build log says so.
- **AUR packages, and git packages from a public host,** never get access
  through `auto`. Their builds reached the LAN with 0.6.0. After the upgrade,
  such a build that fetches from the LAN fails until the package's setting
  is `on`. The build log says so.
- **A LAN git server that redirects to a public host** keeps its local
  answer: the server decides from the host in the URL.

## Alternatives

- **Send the git host and port to the worker, and allow that one
  endpoint.** That is precise, but the worker then resolves a name that the
  package's author can control, and it does not open the other hosts that a
  maintainer's own packages fetch from. It is also more protocol and more
  rules for a case that the threat model does not need.
- **A per-package list of hosts.** Precise, but each package needs manual
  work. Local-source packages are either rare (then `on` for each is enough)
  or most of the server (then `on` globally is enough).
- **Decide at each job.** A DNS lookup at each claim slows down the claim,
  and a name that resolves differently from one build to the next changes
  what the build may reach.
