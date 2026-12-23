# Versioned worker protocol, independently released components

Status: **In progress** (negotiation, docs and the v1 review done; versions for 0.6.0 done; component tags in progress) · Last updated: 2026-12-18

Workers and the server talk a numbered protocol, and that number is the only
thing either side checks. Each component -- server, chroot worker, container
worker, sandbox, CLI -- then has its own version and its own releases. A
worker fix ships without a server release, and a worker built in another
repository, with whatever version scheme it likes, works with any server
that speaks its protocol.

This has to land before the upstream merge ships a release. Until then
nothing on the wire has been deployed outside this fork, so v1 can still be
reshaped freely. Once a release is out, v1 is frozen.

---

## Where things stand

- **Nothing on the wire says which protocol it is.** `aurcache-common/src/worker.rs`
  says it in its header: "A worker and its server are released together, so a
  field is simply required on both ends". A mismatched pair fails as a JSON
  decoding error inside a retry loop, or worse, decodes and means something
  else.
- **Registration is best-effort after enrollment.** A worker that already
  holds a certificate registers on every startup, but carries on and claims
  jobs when that fails (`enroll.rs`, `ensure_enrolled`).
- **Versions are only displayed.** `RegisterRequest::version` and
  `Heartbeat::version` are stored on the `workers` row and shown on the Workers
  page. `aurcache-common/src/version.rs` says outright that nothing compares
  them, and that stays true.
- **The worker's version is wrong.** `aurcache-worker-core` reports
  `env!("CARGO_PKG_VERSION")` (`enroll.rs:41`, `runner.rs:387`), so every worker
  reports worker-core's `0.1.0`, whichever binary it is and whatever release
  it came from. `aurcache-worker`, `-worker-docker`, `-sandbox`, `-chroot` are
  all at `0.1.0`. Only `aurcache` (the server) is at `0.6.0`, which is what the
  AUR packages and the `v0.6.0` tag say for all of them.
- **There is one release line.** One tag (`v0.6.0`) feeds all five PKGBUILDs
  (`archive/refs/tags/v$pkgver`) and both image workflows.
  `docker-worker-publish.yml` insists that every image comes from the same
  commit, precisely because there is no protocol check.
- **Half the protocol is undocumented.** `WorkerApi`'s OpenAPI paths cover
  enrollment, the CA and the admin routes. They leave out claim, source, logs,
  worker log, artifacts, complete, heartbeat and job status: the part a worker
  from another repository most needs.

## 1. The protocol number

A single integer, starting at `1`. Each side speaks a contiguous range of
them, given as its oldest and newest: the server's is
`aurcache_common::worker::SUPPORTED_PROTOCOLS` (`1..=1` today), a worker's is
whatever its code handles. A range rather than a set, because a side that
speaks 1 and 3 but not 2 is not a case worth designing for.

### Negotiated at registration

`RegisterRequest` gains `protocols`, the oldest and newest protocol the
worker speaks (`{"min": 1, "max": 1}`). The server picks the highest protocol in
both ranges, keeps it in memory against the worker's certificate
fingerprint, and returns it in `RegisterStatus`. From then on, everything
that worker sends under its certificate is read as that protocol. No request
carries the number again.

Registration is where this belongs. It is where the worker already describes
itself (name, arches, concurrency, priority, affinity, version, kind), and the
protocol is a property of the worker, not of each request. That also covers
the routes with no JSON body (source, job status, artifact upload) without
anything added to them, and keeps the check in one place instead of on every
request.

### Registration comes before any work

A worker does no work until a registration has succeeded: no claim, no
upload, nothing beyond fetching the CA and registering. If the server cannot
be reached, the worker waits and retries with a backoff. This replaces
today's best-effort re-registration (`ensure_enrolled` in
`aurcache-worker-core/src/enroll.rs`), where a worker that already holds a
certificate logs a failed registration and starts claiming anyway. Under a
negotiated protocol that would let an upgraded worker, started while the
server was down, run under whatever protocol the server recorded for its
previous binary.

Waiting costs nothing: a worker that cannot reach the server to register
could not have claimed a job from it either. The compose case that made
registration best-effort, where the worker starts before the server listens,
becomes a few retries instead of an unregistered start.

Registration stays fast and idempotent. It is an upsert keyed on the
certificate's SPKI fingerprint that never touches approval, leases or builds,
so registering again is always safe: on every startup, after a settings
change (`sync_registration`), and after a refusal as described below.

### Refusing a worker

A registration with no protocol in common is refused:

- **Status:** `426 Upgrade Required`.
- **Body:** a plain-text sentence naming both ranges, for example "this
  server speaks worker protocols 1 to 1; this worker speaks 2 to 3".
  `send_checked` already puts
  the body into the worker's error, so the journal says why.

A registration without the range speaks nothing and is refused the same
way. Nothing has shipped without the field, so there is no pre-protocol
worker to allow.

The worker does not exit on a refusal, because systemd would only restart it
into the same refusal. It logs it once and keeps trying to register at a slow
interval, so a server upgrade is picked up on its own.

### Only in memory

The agreed protocol means something only to the server process that agreed
to it, so it is not stored, and there is no migration. After a server
restart, an upgrade included, the map is empty, and any request from a worker
it does not hold gets:

- **Status:** `428 Precondition Required`, "register first".

The worker registers at once and carries on. Leases and builds are in the
database and untouched by this, so builds running through a server restart
go on. An upgrade that drops a protocol needs nothing of its own: every
worker renegotiates with the new server the same way, and one it can no
longer talk to is refused as above. Dropping a protocol is still a release
note, never a silent change.

The two statuses ask for different things: `428` means register now, `426`
means no protocol in common, so wait and retry slowly.

A refused registration is turned away before anything about the worker is
recorded, so it never reaches the approval list, and a worker can only be
approved once a protocol was agreed. The server logs the refusal, and the
worker's journal carries the `426` body. Showing a worker's agreed protocol on
the Workers page can follow; nothing needs it while there is one protocol.

### What may change within a version

v1 is a contract with workers the server's authors never see, so it has rules:

- **Allowed within v1:** adding a field in either direction, as long as it
  is optional (`Option<_>` or `#[serde(default)]`) and the receiver behaves
  exactly as before when it is absent. Receivers ignore unknown fields; serde
  already does, and nothing may turn on `deny_unknown_fields`. Adding a route
  is allowed too, as long as a worker that never calls it loses nothing.
- **Requires v2:** a new variant in an enum either side receives
  (`MirrorlistOffer`, `MirrorlistPreference`, `BuildOutcome`, `ApprovalStatus`
  in `RegisterStatus`). So does a field becoming required, a field changing
  meaning or shape, a route removed or changing semantics, or a timing
  contract changing: lease length versus heartbeat interval, or when a lease
  ends.

The header comment in `aurcache-common/src/worker.rs` changes from "released
together" to these rules. Each protocol 1 message's JSON is committed as a fixture
that the tests encode and decode against, so a change to a type that would
alter v1 fails CI instead of shipping.

When v2 exists, the server keeps answering v1 for as long as it reasonably
can. Dropping v1 is a release note ("this server needs workers speaking v2 or
later"), not a silent break.

### `version` and `kind` stay opaque

A worker from another repository reports its own version, in its own scheme,
and names itself through `kind`, which is already free-form. The server stores
and shows both and never parses either. Compatibility is the protocol number's
job alone.

### Implementation, for now

With one protocol there is nothing to dispatch on, so protocol 1 is simply
the types in `aurcache-common/src/worker.rs`, used by both ends as today.
What this design adds is small:

- the `PROTOCOLS` range and `ProtocolRange::negotiate` in
  `aurcache-common/src/worker.rs`;
- the range in `RegisterRequest` and the agreed protocol in `RegisterStatus`;
- on the server, the in-memory map from fingerprint to protocol, filled by
  registration and read by the guard that authenticates workers (`WorkerAuth`),
  which answers `428` for a worker it does not hold;
- on the worker, registration before any work, and registering again on a
  `428`;
- the fixtures: `aurcache-common/tests/fixtures/worker-protocol/1/`, one file
  per message, checked by `aurcache-common/tests/worker_protocol.rs`.

No version is passed around, because no code yet behaves differently by
version.

The protocol number names a contract, not a set of types: no type is ever
named after a version, and the types keep evolving as they do today. A later
version will usually not need new types either:

- A field added with a default, that the receiver can do without, is not a
  new version at all (see above).
- A new version is needed when one side must know the other honours
  something, for instance the server relying on a field only a newer worker
  sends. The field is still optional in the type, and the code checks the
  agreed protocol only where the behaviour differs. That is the first time
  the number reaches any code.
- Only a change that cannot be expressed compatibly (a field changing
  meaning, an enum gaining a variant an older side cannot parse) needs the
  old shape kept beside the type, under a descriptive name, with the
  conversion as the one place that knows which protocol gets which.

`RegisterRequest`, `RegisterStatus` and the CA routes stay outside any
version, since they are exchanged before one is agreed: they only ever grow
by optional fields.

## 2. Pre-freeze review of v1

v1 freezes with the release, so anything awkward should be fixed before then:

- **Make the spec complete.** Add the missing routes to `WorkerApi`'s OpenAPI
  paths: claim, source, logs, worker log, artifacts, complete, heartbeat, job
  status. Then `/docs` is the reference for a worker written elsewhere.
- **Document the protocol in prose.** Add `docs/docs/workers/protocol.md`
  covering what OpenAPI cannot: enrollment and mTLS, the lease and heartbeat
  timing, cancellation, the mirrorlist exchange, artifact upload order, and
  the evolution rules above.
- **Read each message once more as a contract.** Look for anything that
  mirrors this server's internals rather than describing the job: field
  names, `Vec<String>` arches and build flags, `JobDescriptor::packages`,
  the settings declarations (`SettingDecl`). Each later fix to one of these
  costs a v2.

### What the reading found (2026-10-15)

**The protocol is not the Rust types.** It is JSON over HTTPS, defined by
`docs/docs/workers/protocol.md` and the fixtures, and any language can speak
it. The types in `aurcache-common` are this repository's implementation, shared
by the server and the workers because both want the same shape today. When one
end wants something else, that end gets its own type, converted at its edge,
and the wire does not change. So `ApprovalStatus`, `Severity`, `DiskUsage` and
`KeptBuild` stay shared with the REST API for now.

**Reading rules.** Both sides ignore unknown fields at any depth, and every
enumeration a peer receives names the value an unknown one reads as
(`#[serde(other)]`, or a field-level reader for `Severity`, whose variant order
is its ranking). A value can then be added within a protocol when its fallback
is an acceptable reading. The fixture test decodes every sample with unknown
fields added, and checks each fallback.

Done:

1. **`interrupted`**, an outcome for "the worker failed, not the build". Setup
   failures, crashes and lost uploads report it. The server abandons the build
   with `EndReason::Interrupted`, which counts against `MAX_ATTEMPTS` like a
   silent worker. Packages that cannot be accepted (none, not a regular file,
   refused with `400`/`413`) still report `failed`, through `PackagesRefused`.
2. **`makepkg_conf`** holds the operator's assignments and the server's
   (`PACKAGER`, `OPTIONS+=(!debug)`), and nothing else. `PKGDEST` and
   `MAKEFLAGS` are the workers'.
3. **Names.** `RegisterRequest::affinity`, `JobDescriptor::expected_packages`
   and `expected_version`, and an optional `RegisterStatus::repo_template`.

Settled before the freeze (2026-11-13):

4. **The lease is the server's.** Every `RegisterStatus` carries
   `lease_ttl_secs` and `heartbeat_interval_secs` (`LEASE_TTL`,
   `WORKER_HEARTBEAT_INTERVAL`, both server variables now). A worker takes
   them from its latest registration, including the one a `428` triggers, so
   a server restarted with other timing is followed. Timing is then no
   longer a property of a protocol. `protocol` is required too: the approval
   poll answers `428` when the server holds no agreement, like every other
   route, instead of answering without one.
5. **One cancel channel.** `GET /jobs/{id}/status` is gone; the heartbeat's
   `cancel` was the only one the workers here used.
6. **The quarantine repository waits for protocol 2.** It belongs to a hold
   feature that does not exist yet. When it does, the server sends
   `quarantine_template` to workers that agreed on 2 and keeps held chains
   away from workers on 1, rather than protocol 1 carrying a rule nobody
   exercises.

Additive, so not blocking:

- Appending to a log is not idempotent: a retried `POST .../logs` whose
  answer was lost duplicates output. An optional offset can come later.
- `CompleteReport` does not list what was uploaded, so the server publishes
  whatever is staged. An optional manifest (names, sizes, digests) can come
  later.

Found on the way and fixed separately: `OPTIONS=(!debug)` replaced the
chroot's whole `OPTIONS` array, so every package was built without `strip`,
`zipman` and `purge`.

## 3. Component versions

Each released binary owns its version. Library crates don't carry a
meaningful version: they get `publish = false` and keep whatever number they
have, since nothing reads it. `aurcache-common` and `aurcache-client` are the
exception: they are published to crates.io with `aurcache-cli`. The two are
versioned together, and every release of them is a breaking bump of both
(0.6 → 0.7 → 0.8). The CLI requires both, and the client `aurcache-common`,
with a caret requirement on the current version (`0.6`), which only ever
matches the release it was built with. The CLI keeps its own version, bumped
by what changed for its users: CLI 0.6.1 may require `aurcache-client` 0.7.

| Component (AUR package) | Crate whose version it reports | Image |
|---|---|---|
| `aurcache-server` | `aurcache` | `aurcache-server` |
| `aurcache-worker` | `aurcache-worker` | `aurcache-worker` |
| `aurcache-worker-docker` | `aurcache-worker-docker` | -- |
| `aurcache-sandbox` | `aurcache-sandbox` | -- |
| `aurcache-cli` | `aurcache-cli` | -- |
| -- (`aurcache-worker-kube`) | `aurcache-worker-kube` | `aurcache-worker-kube` |

The five components with an AUR package start at `0.6.0`, the version the
server, the AUR packages and the `v0.6.0` tag are already at. The Kubernetes
worker's crate is at `0.1.0`, and its first release is 0.7.0, with the other
components. A release's version is above the version of the component's
crate before the release, and `scripts/release.sh` sets the crate to it.
From there each moves on its own: a worker fix releases the worker alone.
Versions may keep matching when components are released together, but no
workspace-wide version enforces that.

`aurcache-worker-core` stops reporting a version of its own. The binary passes
in its own `full_version(component, env!("CARGO_PKG_VERSION"))`: through the
worker config for `aurcache-worker` and `-worker-docker`, and likewise for the
demo worker. The value reaches `RegisterRequest` and `Heartbeat` from there.

### Tags

A release is tagged `<component>-v<version>`, for example
`aurcache-worker-v0.6.1` or `aurcache-server-v0.7.0`. The component is the
first column of the table above. The Kubernetes worker has no AUR package,
so its component is named after its crate and image, `aurcache-worker-kube`.
Several components can be tagged on the same commit. The existing `v0.6.0`
and older tags stay as they are, as history, and no longer start a
workflow.

A binary reports a bare release only when its own component's tag, at its
own version, is on the commit that it was built from:
`full_version(component, env!("CARGO_PKG_VERSION"))`, with the component
spelled as in its tags. The build script collects every tag on `HEAD` into
`AURCACHE_GIT_TAGS`, separated by spaces, and image builds pass every tag on
the commit that they build from. A server built from a commit tagged only
`aurcache-worker-v0.6.1` then reports `0.6.0+g<sha>`, which is accurate: it
is not the `0.6.0` release. Tarball builds (the AUR, crates.io) carry no git
information and report the bare version, as before.

### Packaging

Each PKGBUILD downloads its own tag:
`$url/archive/refs/tags/$pkgname-v$pkgver.tar.gz`. A worker release touches
only `packaging/aurcache-worker`, so the other packages see no update. The
first per-component release of each package makes that switch.

The sandbox is an interface of its own: the server and the workers execute
it with arguments and read what it prints. Within a major version that
interface only grows, and the packages that use it declare
`depends=('aurcache-sandbox>=X.Y.Z')` rather than the exact version. The
maintainer raises that bound by hand when a package needs a newer sandbox.

The server's PKGBUILD pins the sandbox to its own version today
(`"aurcache-sandbox=$pkgver"`). Before any per-component release of the
sandbox or the server, the maintainer replaces that pin by hand, in a commit
on the AUR's `aurcache-server`: `'aurcache-sandbox>=0.6.0'`, a new comment
above `depends`, a `pkgrel` bump and a regenerated `.SRCINFO`. A pull request
then points the gitlink at that commit. This change goes to the AUR first,
like any PKGBUILD change that a release needs, because `release-aur.sh`
changes only the version and the source. The script refuses a package that
pins the sandbox, and the sandbox while the AUR's server pins it. The image
builds use the PKGBUILDs at master's gitlinks, so the server's gitlink pull
request merges before the sandbox's, and a pull request that raises a
package's sandbox bound merges after the sandbox's.

### Images and workflows

| Tag pattern | Builds |
|---|---|
| `aurcache-server-v*` | `aurcache-server` (`docker-build.yml`); `aurcache` hybrid |
| `aurcache-worker-v*` | `aurcache-worker`; `aurcache-demo-worker` |
| `aurcache-worker-kube-v*` | `aurcache-worker-kube` |
| `aurcache-worker-docker-v*`, `aurcache-sandbox-v*`, `aurcache-cli-v*` | no image; the CLI's tag builds the static `aurcli` archives (`release-binaries.yml`) |

Each image is tagged with its component's bare version, such as `0.7.0`.
The newest release of the component also gets `latest`, so a fix to an
older line does not move `latest` back. Releases up to 0.6.0 used the name
of their git tag, such as `v0.6.0`. The demo worker is released with the
chroot worker, at the chroot worker's version.
The hybrid image follows the server's releases, at the server's version. It
bundles the container worker from the same commit, so a fix to the
container worker reaches it with the next server release. When one commit
carries the tags of both, each of its binaries reports its release.
`docker-worker-publish.yml` keeps one job. Its first step maps the ref to
the component to build and the image tags (`scripts/image-tags.sh`, which
`docker-build.yml` uses too). On `master`, the worker and the hybrid image
build in one call, so their shared packager stage builds once. The rule that every image
comes from one commit goes away, because the protocol check replaces it.

Two releases of one component that are pushed minutes apart build in
parallel, and the run that finishes last sets `latest`. When that is the
older release, re-run the run of the newest release.

A release image is built at its tag, from the PKGBUILDs at that commit's
gitlinks. Its pacman packages thus carry the previous `pkgver`-`pkgrel`
until the gitlink pull request of `release-aur.sh` lands. Only the binaries
report the new version.

`latest` is a release's, and a push to `master` and the weekly cron that
refreshes Arch images build the default branch as `git` only. An image that
bundles another component, such as the sandbox in every image or the
container worker in the hybrid one, takes it from the release commit, which
can be newer than that component's last release. A release tag publishes
only when it is pushed, and a manual dispatch publishes only from `master`.
Released images are not rebuilt on a fresh base between releases. The
exception is `aurcache-builder-v2`, a build environment rather than a
component. It holds no AURCache binary, so only `master` builds it, and
every build of it is `latest` too. Its interface to the worker (the `ab`
user, its sudo rules, `/build`, an entrypoint that runs its arguments) only
grows. The older `aurcache-builder`
is 0.5.0's and is no longer published; 0.5.0 runs paru in it, which v2 does
not ship.

### Releasing

Two scripts, both run by a maintainer on their own machine:

1. `scripts/release.sh <component> <version> [<component> <version>...]`
   bumps the crates' `version` (two crates for the chroot worker, which
   carries the demo worker along), refreshes `Cargo.lock`, makes one commit
   on an up-to-date `master`, tags it `<component>-v<version>` for each
   component, and pushes the commit and the tags. GitHub starts no workflow
   for the tags of a push that carries more than three tags, so the script
   pushes `master` with at most three tags in one atomic push, then the
   other tags three at a time. `--no-push` stops after the local commit and
   tags. The repository's ruleset allows a direct push to `master`; it
   refuses only deletion and force-pushes. CI then builds the images and the CLI
   archives. With the CLI, when `aurcache-common` or `aurcache-client`
   changed since their last release, the same commit bumps both to their
   next breaking version, and their two requirements in
   `[workspace.dependencies]`, and refreshes `frontend-rs/Cargo.lock` too.
   The script checks the changed ones and the CLI with
   `cargo publish --dry-run` before the push, and publishes them, in
   dependency order, after the tag is pushed.
2. `scripts/release-aur.sh <component>`, once the tag exists, because the
   tarball that the PKGBUILD downloads only exists from then:
   1. in `packaging/<component>`, set `pkgver` from the tag, reset `pkgrel`,
      point `source` at the component tag, run `updpkgsums` and
      `makepkg --printsrcinfo > .SRCINFO`;
   2. build the package in a clean chroot, so a broken PKGBUILD never
      reaches the AUR. The chroot has only Arch's repositories, so for a
      package that depends on the sandbox, the script first builds the
      sandbox from the AUR's PKGBUILD and installs it in the chroot;
   3. commit and push to the AUR;
   4. commit the new gitlink on a branch and open a pull request for it.

   The script refuses to start while the package repository has changes
   that are not committed, or commits that the AUR does not have, and it
   prints the command that discards them. A rerun finishes a run that
   stopped after the push: when the AUR already has the release, it does
   only the steps of the pull request that are left.

Both stay out of CI because CI holds no credentials for them. Pushing to
the AUR takes the maintainer's AUR SSH key, which is per account, not per
package, and publishing a crate takes their crates.io token. The repository
has no secret for either, and adding one needs an administrator. The
PKGBUILDs carry a real checksum of the tag tarball, as the AUR guidelines
expect for non-VCS sources.

## 4. The CLI and the REST API

The CLI talks the REST API, not the worker protocol, so it gets no
protocol number from this design. Releasing it separately raises the same
question for REST, though. For now, keep REST unversioned, with the same
additive-only rule for fields, and have the CLI show the server's version in
`doctor` (`GET /api/version` already exists). A REST version can follow
the day a breaking change is needed.

## Order

Before the upstream merge leaves draft, because protocol 1 freezes with it:

1. Negotiation at registration, held in memory; registration before any
   work; the `426` and `428` answers and the worker's handling of them.
   **Done.**
2. The protocol docs: the job routes in `WorkerApi`'s OpenAPI paths (a test
   keeps every protocol route there) and `docs/docs/workers/protocol.md`.
   **Done.** The message-by-message reading of section 2 has not been done as
   a pass of its own; whatever it would have found costs protocol 2 once v1
   ships.

With the first release after the merge, since nothing depends on them before
one is cut:

3. Component versions: `version` per binary crate, all at `0.6.0`, and
   worker-core takes it as a parameter. **Done** for 0.6.0, which is tagged
   `v0.6.0` as before: all five components release together, so the plain tag
   still says the right thing. `assemble_version` matching component tags
   comes with item 4.
4. Tags: `assemble_version` matching component tags, per-component image
   builds, `release.sh` and `release-aur.sh`. The PKGBUILD sources switch
   with each package's first per-component release.

## Open questions

- **A versioned registration answer.** `RegisterStatus` belongs to no
  protocol today and only gains fields. It could instead have one shape per
  protocol, every one carrying `protocol`, which the worker reads first to
  pick the shape to decode the rest as. That is why `protocol` is required
  rather than optional. Not needed yet.
- **`426` or `409`?** `426 Upgrade Required` formally expects an `Upgrade`
  header naming a protocol to switch to. It is still the most self-explaining
  status for this, and the body carries the details.
