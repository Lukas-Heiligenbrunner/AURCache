# The repository database in the job

Status: **Proposed** · Last updated: 2026-12-07

A build installs dependencies from the instance's own repository, over plain
HTTP and with `SigLevel = Never`. In this design the server sends that
repository's database with each job, over the worker protocol's mutual TLS,
and the worker installs it in the build as pacman's sync database. pacman
then checks every package from that repository against the checksum that the
database lists for it.

Code is cited from upstream/master at `47e5e1c9`, and pacman from git
`a6f7467d` (v7.1.0-18). Signing for clients is
`design/in-progress/signed-repository.md`, and does not change here.

---

## The problem

A build installs its dependencies as root before makepkg runs: the chroot
worker in its patched makechrootpkg (`packaging/patch-makechrootpkg.py:283-399`),
the container workers in the build agent's root step
(`aurcache-build-agent/src/agent/build/mod.rs:228-267`, `:344-347`). They come
from two places, and neither is authenticated:

- **The instance repository.** The server renders its section for workers
  with `SigLevel = Never` (`aurcache-api/src/worker.rs:94-101`), and sends it
  at registration (`worker.rs:352`). Each worker appends it to every build's
  `pacman.conf` (`aurcache-worker-core/src/repo.rs:244`). It points where
  `AURCACHE_PUBLIC_URL` says, which is plain HTTP unless the operator gives an
  `https` URL (`worker.rs:77-88`).
- **The official repositories.** The server's base configuration sets
  `SigLevel = Never` in `[options]` (`aurcache-utils/src/job_config.rs:75`).
  For x86_64, mirror ranking keeps plain-HTTP mirrors
  (`pacman-mirrors/src/benchmark.rs:51-54`). Other architectures use a
  configured mirrorlist or the builder image's
  (`aurcache-scheduler/src/mirrorlist.rs:9-11`), and Arch Linux ARM's default
  mirrorlist is plain HTTP.

So someone on the path between a worker and either source can serve another
dependency. The build installs it as root, and the server then publishes
whatever the build produced, signed if the server signs. Signing protects
clients from that attacker, but not builds.

The job protocol is closed to that attacker. It runs over TLS with the
worker's client certificate, which the server checks in the handshake
(`aurcache-api/src/init.rs:66`) and the worker routes require (`WorkerAuth`,
`worker.rs:136-178`).

This design closes the first path only. A build is protected end to end only
where its official packages also come over `https` or are verified. Two
pieces of separate work cover the second path:

- **An `https`-only filter for mirror ranking**, a small PR of its own.
- **Verifying the official repositories in builds**, a design of its own,
  with its own concerns: each builder image's keyring, Arch Linux ARM's keys,
  emulated builds.

---

## What pacman does with a sync database

The design rests on two behaviours, read in pacman's source. The tests below
prove each one.

1. **Each package is checked against the database's `%SHA256SUM%`, under
   `SigLevel = Never` too.** `_alpm_pkg_validate_internal` checks the
   checksum whenever it does not check a signature for the package
   (`lib/libalpm/be_package.c:303-327`). `Never` clears the package
   signature bit, and a section's `SigLevel` masks what `[options]` says
   (`src/pacman/conf.c:490-496`, merged at `:1420`), so under `Never` the
   checksum is always checked. Every package of a transaction goes through
   that check before it is loaded (`lib/libalpm/sync.c:1027`), and
   `pacman -Sw` runs it before it returns (`sync.c:1275-1281`). A mismatch is
   `invalid or corrupted package (checksum)`. An entry without `%SHA256SUM%`
   is not checked at all (`be_package.c:318`). Every entry that the server
   writes has one (`pacman-repo-utils/src/describe.rs:28`).
2. **A repository with `Usage = Search Install` is never refreshed, never
   upgraded from, and still installed from.** `alpm_db_update`, which `-Sy`
   calls, skips a database without `Sync` (`lib/libalpm/be_sync.c:174`,
   `:234`). Resolving a target or a dependency asks for `Install` or
   `Upgrade`, so `Install` alone is enough (`lib/libalpm/deps.c:650`, `:680`).
   `alpm_sync_sysupgrade` skips a database without `Upgrade`, for literal
   upgrades and `replaces=` alike (`sync.c:229`), so the instance repository
   stays out of any `-Su`. Under `DatabaseNever`, pacman neither downloads
   nor checks a database's `.sig` (`be_sync.c:108`, `:210`). When the
   database file is missing, the repository is empty: pacman warns
   `database file for '<name>' does not exist` (`src/pacman/callback.c:348-353`),
   loading the database fails (`be_sync.c:431-433`), and so does any install
   that needs one of its packages.

---

## Design

### The protocol: two optional fields

A worker asks for the database in its claim, and the job that answers it
carries the database:

```rust
pub struct ClaimRequest {
    pub mirrorlist: MirrorlistPreference,
    /// Whether the worker installs the repository database that a job
    /// carries ([`JobDescriptor::sync_db`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wants_sync_db: bool,
}

pub struct JobDescriptor {
    // ...
    /// The database of the repository that the build installs dependencies
    /// from, for a worker that asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_db: Option<SyncDb>,
}

pub struct SyncDb {
    /// The `pacman.conf` section that it is the database of, so pacman's
    /// `<repo>.db`.
    pub repo: String,
    /// `<repo>.db.tar.gz` as published, base64.
    pub archive: String,
}
```

Both fields are optional, and an absent one means what it means today, so
protocol 1 allows them (`aurcache-common/src/worker.rs:15-16`). The mirrorlist
already rides the claim the same way: the claim says what the worker holds
(`MirrorlistPreference`, `worker.rs:182-194`), and the job answers with a
`MirrorlistOffer` (`worker.rs:257`). Each field gets a fixture beside
`job_descriptor_ssh_key.json` under
`aurcache-common/tests/fixtures/worker-protocol/1/`, and a line in
`docs/docs/workers/protocol.md`.

**No registration field.** The claim already tells the server which workers
want the database, so `RegisterRequest` stays as it is.

### The server

`job_descriptor::descriptor` (`aurcache-utils/src/job_descriptor.rs:14`)
fills `sync_db` when the claim asks, from a new `Repository` method that reads
`<root>/<arch>/<name>.db.tar.gz`. `repo` is the repository's name, the same
name that `repo_template`'s section has.

- **No lock.** The method opens the published file, as `Repository::listed`
  does (`aurcache-utils/src/repository.rs:684`) and as the repository port
  does (`aurcache-api/src/custom_file_server.rs:99`). An update writes each
  database beside the old one and renames it over (`repository.rs:1039-1084`,
  `:1103`), so the open file is one whole database, old or new. A plan moves
  package files in before it renames the databases (`repository.rs:966-992`),
  so a database never lists a file that is not there yet.
- **Read after the claim.** The descriptor is built after the build is
  claimed, so the database lists every dependency that the build was promoted
  for: a dependency is published, its files and databases renamed into place,
  before its dependents are promoted (`aurcache-utils/src/publish.rs:115-127`).
- **A failure to read it** fails the claim, as any failure to build the
  descriptor does today: the lease runs out, and the reaper fails the build
  and queues a fresh one within the retry budget
  (`aurcache-scheduler/src/lease_reaper.rs:4-9`).
  `Repository::init` creates a database for every platform at start
  (`repository.rs:595-599`), so a missing one is not expected.

**The size.** This instance's own repository, 380 packages and signed, has a
136 KB `repo.db`, which is 182 KB in base64. Each claimed job carries that
much more JSON, once. An idle claim is a `204` and carries nothing. A
checksum echo, as the mirrorlist has, could skip an unchanged database, but
`repo.db` changes with nearly every publish, so it would rarely save
anything.

### Older peers

- **An older server** ignores `wants_sync_db` and sends no `sync_db`. The
  worker then builds as it does today: the section as rendered, synced over
  HTTP. An attacker on the path cannot strip the field, because the answer
  comes over the same mutual TLS, from a server certificate that the
  worker's pinned CA issued ([below](#prerequisite-the-worker-trusts-only-its-ca)).
- **An older worker** does not ask, and gets no database.

### Prerequisite: the worker trusts only its CA

The worker's clients add the pinned CA with reqwest's `add_root_certificate`
(`aurcache-worker-core/src/client.rs:268`, `:310`), which adds it to the
platform's roots rather than replacing them. So a publicly trusted
certificate for the name that the worker dials passes too, and whoever holds
one could answer the claim. Lukas-Heiligenbrunner/AURCache#516 makes the pin
exclusive, and goes first.

### The worker

The runner asks for the database when its executor installs one and the
worker has a repository section. A new `Executor` method says whether it
installs one (no by default), so the demo worker does not ask.

With `job.sync_db`, a new `RepoSection` method gives the build's section with
one more line:

```
[repo]
SigLevel = Never
Usage = Search Install
Server = http://…/$arch
```

The same method refuses a database whose `repo` is not one path component, or
is not the section's name, and the worker then fails the job before it
starts. The section that the client keeps stays as rendered
(`aurcache-worker-core/src/repo.rs:61-137`). Without a database, nothing
changes.

`SigLevel` stays `Never`. The database comes over an authenticated channel,
and each package is checked against it. Packages still come from the
`Server =` line, over plain HTTP. `Upgrade` is left out: installing needs
only `Install`, and without it the repository stays out of any `-Su`
(behaviour 2).

**The database goes in at `/var/lib/pacman/sync/<repo>.db`**, in the build's
root, before pacman first runs there. The path is fixed and never read from
the build's `pacman.conf`: `DBPath` there comes from the job's `pacman_conf`,
which the server writes, and in the chroot worker the copy runs as root on
the host, so `DBPath = /../../x` would put the file outside the build's root.
The patched script's own dependency check already reads that fixed path
(`pacman --dbpath "$copydir/var/lib/pacman"`, `patch-makechrootpkg.py:370`),
so a `pacman_conf` that moves `DBPath` is already unsupported. With one, the
staged file goes unread, and a build that needs a dependency from the
instance repository fails with pacman's missing-database message. The build
agent follows the same rule.

#### Container workers: Docker, Kubernetes, hybrid

- `BuildSpec` gains `sync_db: Option<SyncDb>`, the protocol's type, as
  `vcs_sources` reuses `JobVcsSource` (`aurcache-build-agent/src/spec.rs:7`),
  with `#[serde(default, skip_serializing_if = "Option::is_none")]` as `ssh`
  has (`spec.rs:44-46`). `spec::for_job` copies it from the job and takes the
  section with the `Usage` line (`aurcache-worker-container/src/spec.rs:22-59`).
  Both workers call it, and the hybrid image runs the Docker worker.
- **In the spec, not as a third file.** The Docker worker writes the spec
  into the build's directory (`aurcache-worker-container/src/input.rs:14-19`),
  and the Kubernetes worker streams it through the existing `receive` exec
  (`input.rs:24-30`, `aurcache-worker-kube/src/transfer.rs:89-112`), so both
  carry the database with nothing else changed. A third input would change
  the hand-in stream, and that is the next interface
  (`aurcache-build-agent/src/handin.rs:1-8`).
- The agent's `configure_pacman` (`agent/build/mod.rs:309-321`) checks that
  `repo` is one path component (`is_one_name`, `:211`) and writes the archive
  to `/var/lib/pacman/sync/<repo>.db`. A failure is `SetupStep::Config`. The
  `pacman -Sy` that follows skips it and syncs the other repositories
  (`:344-347`).
- **Interface 1 stays.** The field is optional, and a sample that carries it
  is appended to `tests/fixtures/interface-1/spec.json`, as the `ssh` sample
  was. An agent older than its worker ignores the field. Its builds then have
  an instance section that is never synced and has no database, so a build
  that needs a dependency from the instance repository fails at its install
  (`Setup { Dependencies }`, so `Failed`), with pacman's
  `database file for 'repo' does not exist` in its log. It fails closed.

  Such an agent only comes from a deliberate pin. The Docker worker's agent
  is packaged with it, unless `WORKER_BUILD_AGENT` names another. The
  Kubernetes worker requires `WORKER_KUBE_AGENT_IMAGE`
  (`aurcache-worker-kube/src/config.rs:128`), and the manifest sets it to the
  dispatcher's own image, pulled `Always` (`kubernetes/kube-worker/worker.yaml:65-66`,
  `:96-97`), so skew there makes the agent newer, not older. An older agent
  comes only from a pinned digest, or from `IfNotPresent` on a node that
  holds an older image under the same tag. The next interface would turn
  this into a clear refusal of every build, but the Kubernetes worker refuses
  a pod whose agent speaks another interface (`transfer.rs:261-266`), so agent
  images and workers would have to move together, for a case that already
  fails closed. A docs line covers it instead.

#### The chroot worker

- **The reconcile reads the claim's database.** Before each build, the
  worker reconciles its shared package cache against `repo.db`
  (`aurcache-worker/src/job.rs:237`), which `RepoDbs` fetches over HTTP and
  keeps parsed, by URL, to replay on a `304` (`aurcache-worker/src/repo_db.rs:28-97`).
  With `job.sync_db`, the reconcile parses the claim's bytes instead
  (`cache::parse_repo_db`, `cache.rs:1107`), so the cache and the build agree
  on one authenticated database. Without one, it uses `RepoDbs` as today.
- **The promote keeps its HTTP fetch.** After the build, the worker checks
  what it promotes into the shared cache against a fresh `repo.db`
  (`job.rs:683`, `cache.rs:595`), so that it does not restore bytes that a
  rebuild has replaced since the claim, and that a concurrent build would
  then find in its read-only cache and refuse. The claim's database cannot
  give that fresher view. That fetch only decides what the cache keeps: a
  forged answer can drop a good file, which costs a download, or keep a stale
  one, which pacman refuses at install as it does today. Each file's record
  holds the checksum that it was verified against, and the next reconcile hashes
  again any file whose record differs from its own claim's database
  (`cache.rs:684-700`). So `RepoDbs` stays the cache of what comes over HTTP,
  and it serves the promote, and the reconcile when the server sends no
  database.
- `devtools::write_configs` (`devtools.rs:566-598`) writes the archive into
  the job's config directory as `<repo>.db`, beside the two `pacman.conf`
  files, and writes the build's with the section from the `RepoSection`
  method. The worker passes the file's path as `AURCACHE_SYNC_DB`, which
  goes into `DEVTOOLS_ENV` (`devtools.rs:32-34`) and into the script's
  `check_root` list (`patch-makechrootpkg.py:231-237`).
- The patched script installs it where it installs the two configurations,
  before the `sync-databases` container and before anything of the build's
  runs in the copy (`patch-makechrootpkg.py:283-308`):
  `install -Dm644 "$AURCACHE_SYNC_DB" "$copydir/var/lib/pacman/sync/${AURCACHE_SYNC_DB##*/}"`.
  It refuses `AURCACHE_SYNC_DB` without `AURCACHE_PACMAN_CONF`, or a file
  name that does not end in `.db`. The `pacman -Sy` that follows leaves the
  file alone, and the dependencies are downloaded and installed against it
  (`:316-399`).
- The worker relies on the script doing this, so `INTERFACE` becomes `"4"`
  in both places (`patch-makechrootpkg.py:59`, `aurcache-worker/src/build.rs:37`).
  The worker refuses to start with a script of interface 3.
- `build-once` has no server and no instance repository, and does not
  change.

### More than one repository

`SyncDb::repo` names the section that the database belongs to, so the field
carries over to `design/proposed/build-targets.md` and
`multiple-repositories.md` without a protocol of its own. Under protocol 1,
the database is the first repository's, for `job.arch`. Once the job carries
a `JobRepository { name, dir, cache }` (the next protocol, which
`build-targets.md` adds), the server sends that repository's database, with
`repo` equal to its `name`, and the chroot worker reconciles `cache` against
it. A build that installs from several instance repositories at once would
need a list, which is another optional field.

---

## What it closes

- **The instance-repository path**, on every instance, signing or not, once
  its server and its workers both have this. Every dependency from that
  repository whose entry has a checksum is checked, and pacman refuses any
  other bytes for it.
- **No replay.** The database comes from the server itself, with the job, so
  nobody can serve an older one in its place.
- **Large packages are unaffected.** They still come from the repository
  port, or whatever serves it. Only the database travels in the job.

It does not close the official repositories' path
([The problem](#the-problem)).

---

## Timing

- **A dependency published during the build.** The build installs what its
  database lists, as it does today with the database that it synced.
- **A dependency retired during the build.** Its file stays on disk until
  the sweep has found it unlisted for `RETIRED_PACKAGE_GRACE`, a day by
  default (`aurcache-scheduler/src/retired_packages.rs:16-18`). The database
  is read at the claim, so the time before the download grows by what comes
  in between: the source download, the image pull, the pod's scheduling, a
  refresh of the base chroot. That is minutes against a day. With a grace of
  minutes, a build can find a file gone, as a client can.
- **A dependency rebuilt under the same file name**, for example by a
  rebuild that keeps the version. The plan renames the new file over the old
  one (`repository.rs:966-980`). A build whose database lists the old one
  downloads the new bytes, and pacman refuses them. Today that window runs
  from the build's `pacman -Sy`, through the image upgrade, to the download.
  It now starts at the claim, and also spans the source download, the image
  pull, the pod's scheduling or the chroot's refresh, so it grows by minutes.
  The refusal is `Setup { Dependencies }`, so `Failed`, and the build is not
  queued again. Building it again succeeds.

---

## Tests

Regressions go into the existing suites.

- **Protocol** (`aurcache-common`): the two new fixtures parse, and the
  existing ones still parse, without a database.
- **Server** (`aurcache-utils`, `aurcache-api`): a claim that asks gets the
  platform's current database under the repository's name, and one that does
  not ask gets none.
- **Worker core**: the runner asks only when the executor installs the
  database and there is a section. The `RepoSection` method adds the `Usage`
  line, leaves the name, `SigLevel` and `Server` alone, and refuses a `repo`
  that is another section's name or not one path component.
- **Container workers**: `spec::for_job` with a database gives `sync_db` and
  the `Usage` line, and without one the spec of today. The agent's
  `configure_pacman` writes the archive at the fixed path, and refuses a
  `repo` that is not one path component. `tests/interface.rs` reads the new
  sample.
- **Chroot worker**: the reconcile uses the claim's database when there is
  one, and `RepoDbs` otherwise. `INTERFACE` is `"4"` in both places
  (`build.rs:225-229` checks that they agree), `DEVTOOLS_ENV` carries
  `AURCACHE_SYNC_DB`, and `write_configs` writes the file and the line.
- **`scripts/test-build-agent.sh`**: the repository that stands for
  AURCache's (`thief`, leg 2) is given to the build as `sync_db`, with the
  `Usage` line. Its HTTP server serves a `repo.db` that lists a different
  version of the dependency, and the build must install the one that
  `sync_db` lists: pacman behaviour 2, under the agent. A new leg, which
  stops before makepkg, serves a dependency whose bytes are not the ones
  that `sync_db` describes, and must end in `Setup { Dependencies }`:
  behaviour 1. Leg 4 (arm64 under emulation) gets the same repository.
- **`scripts/test-sandbox.sh`**: the patched script is run with
  `AURCACHE_SYNC_DB`, and its local repository (`file:///srv/aurcache`,
  `test-sandbox.sh:172`) gets the same two checks: a served database that
  differs from the staged one, and a dependency whose bytes differ from what
  the staged one lists, which must fail at `pacman -Sw`. It also checks that
  a `DBPath` in the configuration does not move the staged file, and that
  the script refuses `AURCACHE_SYNC_DB` alone, and a name without `.db`.
- **The kind suite**: its `repository` leg, where `kube-e2e-app` builds
  against `kube-e2e-dep` from the instance repository
  (`tests/e2e/topologies/kube/run.sh:642-650`), then runs through the claim,
  `receive` and the agent. The PR runs it with the `run-e2e-kube` label, and
  `test-e2e-hybrid.sh` once by hand.

No end-to-end suite runs the chroot worker through a dependency chain:
`test-e2e.sh`'s `hello` has no dependency from the instance repository.
`test-sandbox.sh` covers the script, and the worker's unit tests cover what
the worker hands it.

---

## Pull requests

Each one builds and passes its tests alone, after #516.

1. **The protocol fields and the server.** `ClaimRequest::wants_sync_db`,
   `JobDescriptor::sync_db`, the `Repository` method, the fixtures and
   `docs/docs/workers/protocol.md`. No worker asks yet.
2. **The container workers.** The `Executor` method and the runner's
   request, the `RepoSection` method, `BuildSpec::sync_db` with its sample,
   the agent's install, and the `test-build-agent.sh` legs. Docs: in
   `docs/docs/workers/docker.md` and `kubernetes.md`, that an agent older
   than its worker (a `WORKER_BUILD_AGENT` override, a pinned agent image)
   fails builds that need a dependency from the instance repository.
3. **The chroot worker.** The reconcile on the claim's database, the config
   file and `AURCACHE_SYNC_DB`, the patch with `INTERFACE = "4"`, and the
   `test-sandbox.sh` checks. Docs: the bullet under "Limits" in
   `docs/docs/Configuration/pacman-repo.md` (`:315-316`) says what workers
   check, that it takes a server and workers that both have this, and that
   the official repositories stay unchecked.

---

## Known limitations

- **The official repositories stay open** to the same attacker
  ([The problem](#the-problem)).
- **The worker is the trust anchor.** The build trusts the database because
  the worker put it there. Nothing in the build checks it end to end, and a
  compromised worker could hand the build anything, as it can today.
- **Builds can still be failed.** An attacker on the path cannot swap a
  dependency from the instance repository, but can refuse it or serve other
  bytes, and the build fails. A checksum refusal is `Failed` and is not
  queued again.
- **An entry without `%SHA256SUM%` installs unchecked**, as under `Never`
  today. Only a database that something other than the server wrote can hold
  one.
- **An older worker or server keeps today's behaviour.** The server sees
  which workers ask for the database, but not whether an older, pinned agent
  installed it.
- **A copy of the repository that lags the server.** A worker whose
  `AURCACHE_REPO_URL` points at a mirror or a cache gets a database that can
  list files that the copy does not have yet. Such a build fails, where today
  it would install an older version.

---

## Later: the build checking the database itself

On a signing instance, the job could also carry the instance key, and the
build could require the database's signature
(`PackageNever DatabaseRequired TrustedOnly`), so that the build verifies the
database itself rather than trusting the worker. That only adds to this
design.

---

## Alternatives

**A separate route on the worker listener.** `GET /api/worker/repo/<arch>/db`,
fetched after the claim. It costs a second request per job and its failure
path, and a rule to tell an older server's `404` from any other failure, so
the route could never answer `404` itself. The claim already returns the job
over the same channel, and an optional field there needs neither. Not
adopted.

**A signing key per job.** The job would carry the instance key
(`repo_key`), each build would import it and sign it locally in a keyring of
its own, and the section would require the database's signature with
`PackageNever DatabaseRequired TrustedOnly`. The server would rewrite every
unsigned database at start, so that the key could come with every job. Its
costs:

- It protects only instances that sign, and `AURCACHE_SIGN` is opt-in.
- It does not stop replay: pacman checks that a signature is trusted, not
  that the database is the latest. An older signed `repo.db` passes.
- pacman downloads a database and its signature in two requests, which can
  straddle the two renames, so each worker's sync would need a second try.
- The rewrite at start would stop a server that runs today, on a database
  that cannot be read or a plan that cannot finish.

Not adopted: the database in the job protects every instance, has no replay
and no window, and changes nothing at start.

**Serving the packages over mTLS too.** The worker would proxy or fetch every
byte of every dependency. A Kubernetes pod is reachable only through `exec`,
so dependencies would stream through the API server. The only gain is that
the repository port could be closed to builds, and the checksums already make
what comes over it safe. Not adopted.

**Opening the worker listener to builds**, with `Server =` pointing at it.
Registration answers without a client certificate
(`aurcache-api/src/worker.rs:277`, `init.rs:66`), so a build could file one,
and neither the chroot worker's firewall (`aurcache-worker/src/build_firewall.rs:12-21`)
nor the Kubernetes NetworkPolicy (`kubernetes/kube-worker/networkpolicy.yaml:40-52`)
can open the port to pacman alone. Not adopted.

**A TLS listener for the repository.** A new port, its certificate's names,
the CA in every build and a rule in each policy, for what an `https` public
URL already offers. Not adopted.
