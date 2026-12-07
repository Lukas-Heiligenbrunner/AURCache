# Workers fetching the repository database over mTLS

Status: **Proposed** · Last updated: 2026-12-07

A build installs its dependencies from the instance's own repository, over
plain HTTP and with `SigLevel = Never`. This doc has each worker fetch that
repository's database from the server over the worker protocol's mutual TLS,
and install it in the build as pacman's sync database. pacman then checks
every package that it downloads against the checksum that the database lists
for it.

Code is cited from upstream/master at `47e5e1c9`, and pacman from git
`a6f7467d` (v7.1.0-18). Signing for clients is
`design/in-progress/signed-repository.md`, and does not change here.

---

## The problem

- The server renders the `[repo]` section for workers with
  `SigLevel = Never` (`backend/aurcache-api/src/worker.rs:94-101`) and sends
  it at registration (`worker.rs:352`). Each worker appends it to the
  `pacman.conf` of every build (`aurcache-worker-core/src/repo.rs:244`).
- The section points where `AURCACHE_PUBLIC_URL` says, which is plain HTTP
  unless the operator gives an `https` URL (`worker.rs:77-88`).
- Each build syncs that section's database with `pacman -Sy`, and installs
  its dependencies from it as root before makepkg runs: the chroot worker in
  its patched makechrootpkg (`packaging/patch-makechrootpkg.py:283-399`), the
  container workers in the build agent's root step
  (`aurcache-build-agent/src/agent/build/mod.rs:228-267`, `:344-347`).

So someone on the path between a worker and the repository can serve another
`repo.db`, and with it another dependency. The build installs it as root, and
the server then publishes whatever the build produced, signed if the server
signs. Signing protects clients from that attacker, but not builds.

The job protocol is closed to that attacker. It runs over TLS with the
worker's client certificate, which the server checks in the handshake
(`aurcache-api/src/init.rs:66`) and the worker routes require (`WorkerAuth`,
`worker.rs:136-178`).

---

## What pacman does with a sync database

The design rests on two behaviours, read in pacman's source.
[Tests](#tests) proves each one.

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
2. **A repository whose `Usage` lacks `Sync` is never refreshed, and is
   still installed from.** `alpm_db_update`, which `-Sy` calls, skips its
   database (`lib/libalpm/be_sync.c:174`, `:234`). Resolving a target or a
   dependency only asks for `Install` or `Upgrade` (`lib/libalpm/deps.c:650`,
   `:680`). Under `DatabaseNever`, pacman neither downloads nor checks a
   database's `.sig` (`be_sync.c:108`, `:210`). When the database file is
   missing, the repository is empty: pacman warns
   `database file for '<name>' does not exist` (`src/pacman/callback.c:348-353`),
   loading the database fails (`be_sync.c:431-433`), and so does any install
   that needs one of its packages.

---

## Design

### The server: one route

`GET /api/worker/repo/<arch>/db`, on the worker listener, behind
`WorkerAuth`. It answers the current database archive of that platform,
`<root>/<arch>/<name>.db.tar.gz`.

- **No lock.** The route opens the published file, as the repository port
  does (`aurcache-api/src/custom_file_server.rs:99`). An update writes each
  database beside the old one and renames it over
  (`aurcache-utils/src/repository.rs:1039-1084`, `:1103`), so the open file
  is one whole database, old or new. A plan moves package files in before it
  renames the databases (`repository.rs:966-992`), so a database never lists
  a file that is not there yet.
- **Never a 404.** A worker reads a 404 as an older server
  ([below](#an-older-server)). So the route takes the architecture as text
  and answers 400 for one that is not a platform. A missing database is a
  500: `Repository::init` creates one for every platform at start
  (`repository.rs:595-599`).
- **Protocol 1.** A route is allowed "if a worker that never calls it loses
  nothing" (`aurcache-common/src/worker.rs:20`), so `PROTOCOLS` stays
  `1..=1`. The route goes into `WorkerApi`'s OpenAPI paths and
  `docs/docs/workers/protocol.md`.

### An older server

An older server has no such route, and answers 404 over the same mutual TLS.
The worker then builds as it does today: the section as rendered, synced over
HTTP. An attacker on the path cannot forge that 404, because the worker
accepts only a server certificate that its pinned CA issued
([Prerequisite](#prerequisite-the-worker-trusts-only-its-ca)).

Any other failure (no connection, a 5xx, a 403) fails the job before it
starts. The worker reports that as `Interrupted`
(`aurcache-worker-core/src/report.rs:139-146`), and the server queues the
build again, up to `MAX_ATTEMPTS`. It never falls back to HTTP.

### Prerequisite: the worker trusts only its CA

The worker's clients add the pinned CA with reqwest's `add_root_certificate`
(`aurcache-worker-core/src/client.rs:268`, `:310`), which adds it to the
platform's roots rather than replacing them. So a publicly trusted
certificate for the name that the worker dials passes too, and whoever holds
one could answer the route with another database, or with a 404. This design
relies on a separate change that makes the pin exclusive.

### The worker: one fetch per job

After it claims a job, the worker fetches the database for `job.arch`
through a new `WorkerClient::repo_db(arch) -> Result<Option<Vec<u8>>>`, which
is `None` on a 404. With a database, the build's instance section gains one
line, from a new `RepoSection` method:

```
[repo]
SigLevel = Never
Usage = Search Install Upgrade
Server = http://…/$arch
```

The database goes into the build as `<DBPath>/sync/<name>.db`, before pacman
first runs there. `<name>` is the section's name, and `DBPath` is the build
configuration's: `/var/lib/pacman/` unless the operator's `pacman_conf` sets
another. The section that the client keeps stays as rendered
(`repo.rs:61-137`). Without a database, nothing changes.

`SigLevel` stays `Never`. The database comes over an authenticated channel,
and each package is checked against it. Packages still come from the
`Server =` line, over plain HTTP.

The database is fetched after the claim, so it lists every dependency that
the build was promoted for. A dependency is published, its files and
databases renamed into place, before its dependents are promoted
(`aurcache-utils/src/publish.rs:115-127`).

#### Container workers: Docker, Kubernetes, hybrid

- `aurcache_worker_container::job::prepare`
  (`aurcache-worker-container/src/job.rs:38-58`) fetches the database beside
  the source. Both workers call it (`aurcache-worker-docker/src/executor.rs:215`,
  `aurcache-worker-kube/src/executor.rs:452`), and the hybrid image runs the
  Docker worker.
- `BuildSpec` gains an optional field, with
  `#[serde(default, skip_serializing_if = "Option::is_none")]` as `ssh` has
  (`aurcache-build-agent/src/spec.rs:44-46`). `spec::for_job` fills it and
  adds the `Usage` line together (`aurcache-worker-container/src/spec.rs:22-59`).

  ```rust
  /// The instance repository's database, which the worker fetched from the
  /// server, to install as the sync database of `repo`.
  pub sync_db: Option<SyncDb>,

  pub struct SyncDb {
      /// The `pacman.conf` section that it is the database of.
      pub repo: String,
      /// The database archive, base64.
      pub archive: String,
  }
  ```
- **In the spec, not as a third file.** The Docker worker writes the spec into
  the build's directory (`aurcache-worker-container/src/input.rs:14-19`), and
  the Kubernetes worker streams it through the existing `receive` exec
  (`input.rs:24-30`, `aurcache-worker-kube/src/transfer.rs:89-112`), so both
  carry the database with nothing else changed. A third input would change
  the hand-in stream, and that is the next interface
  (`aurcache-build-agent/src/handin.rs:1-8`). Base64 makes the compressed
  database a third larger.
- The agent's `configure_pacman` (`agent/build/mod.rs:309-321`) checks that
  `repo` is one path component (`is_one_name`, `:211`) and writes the archive
  into the sync directory. A failure is `SetupStep::Config`. The
  `pacman -Sy` that follows skips it and syncs the other repositories
  (`:344-347`).
- **Interface 1 stays.** The field is optional, and a sample that carries it
  is appended to `tests/fixtures/interface-1/spec.json`, as the `ssh` sample
  was. An agent that predates the field ignores it. Its builds then have an
  instance section that is never synced and has no database, so a build that
  needs a dependency from the instance repository fails at its install
  (`Setup { Dependencies }`, so `Failed`), with pacman's
  `database file for 'repo' does not exist` in its log. That happens only
  with an agent override older than the worker (`WORKER_BUILD_AGENT`,
  `WORKER_KUBE_AGENT_IMAGE`), and it fails closed.

#### The chroot worker

- The worker already fetches `repo.db` for each job, from the repository URL,
  to reconcile its shared package cache (`aurcache-worker/src/job.rs:237`,
  `repo_db.rs`). That fetch goes through the route instead, and the reconcile
  parses the same bytes that the build gets. After a 404, the reconcile
  fetches over HTTP as today. The fetch after the build, which decides what
  the shared cache keeps (`job.rs:683`), stays as it is: every later build
  checks what it installs from the cache against its own database.
- `devtools::write_configs` (`devtools.rs:566-598`) writes the archive into
  the job's config directory as `<name>.db`, beside the two `pacman.conf`
  files, and adds the `Usage` line to the build's. The worker passes the
  file's path as `AURCACHE_SYNC_DB`, which goes into `DEVTOOLS_ENV`
  (`devtools.rs:32-34`) and into the script's `check_root` list
  (`patch-makechrootpkg.py:231-237`).
- The patched script installs it where it installs the two configurations,
  before the `sync-databases` container and before anything of the build's
  runs in the copy (`patch-makechrootpkg.py:283-308`):
  `install -Dm644 "$AURCACHE_SYNC_DB" "$copydir$dbpath/sync/${AURCACHE_SYNC_DB##*/}"`,
  with `dbpath` read with `pacman-conf DBPath`, as the script reads
  `CacheDir`. It refuses `AURCACHE_SYNC_DB` without `AURCACHE_PACMAN_CONF`,
  or a file name that does not end in `.db`. The `pacman -Sy` that follows
  leaves the file alone, and the dependencies are downloaded and installed
  against it (`:316-399`).
- The worker relies on the script doing this, so `INTERFACE` becomes `"4"`
  in both places (`patch-makechrootpkg.py:59`, `aurcache-worker/src/build.rs:37`).
  The worker refuses to start with a script of interface 3.
- `build-once` has no server and no instance repository, and does not
  change.

---

## What it protects

- Every instance, signing or not, once both its server and its workers have
  this.
- Every dependency from the instance repository whose entry has a checksum:
  pacman refuses any other bytes for it.
- **No replay.** The database comes from the server itself, after the claim,
  so nobody can serve an older one in its place.
- **Large packages are unaffected.** They still come from the repository
  port, or whatever serves it. Only the database goes through the worker
  protocol, once per job.

---

## Timing

- **A dependency published during the build.** The build installs what its
  database lists, as it does today with the database that it synced at the
  start.
- **A dependency retired during the build.** Its file stays on disk until
  the sweep has found it unlisted for `RETIRED_PACKAGE_GRACE`, a day by
  default (`aurcache-scheduler/src/retired_packages.rs:16-18`). The database
  is fetched at the claim rather than at the build's sync, so the time before
  the download grows by what comes in between: the source download, the
  image pull, the pod's scheduling, a refresh of the base chroot. That is
  minutes against a day. With a grace of minutes, a build can find a file
  gone, as a client can.
- **A dependency rebuilt under the same file name.** The plan renames the new
  file over the old one (`repository.rs:966-980`). A build whose database
  lists the old one downloads the new bytes and fails the checksum. Builds
  today have the same window, between their sync and the download.

---

## Tests

Regressions go into the existing suites.

- **Server** (`aurcache-api`): the route answers the platform's current
  database to an approved worker, refuses a request without a worker
  certificate, and answers 400 for an unknown architecture. A test keeps
  every protocol route in `WorkerApi`'s paths.
- **Worker core**: `repo_db` gives `None` on a 404 and an error on any other
  failure. The `RepoSection` method adds the `Usage` line, and leaves the
  name, `SigLevel` and `Server` alone.
- **Container workers**: `spec::for_job` with a database gives `sync_db` and
  the `Usage` line, and without one the spec of today. The agent's
  `configure_pacman` writes the archive, and refuses a `repo` that is not
  one path component. `tests/interface.rs` reads the new sample.
- **Chroot worker**: `INTERFACE` is `"4"` in both places (`build.rs:225-229`
  checks that they agree), `DEVTOOLS_ENV` carries `AURCACHE_SYNC_DB`, and
  `write_configs` writes the file and the line.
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
  the script refuses `AURCACHE_SYNC_DB` alone, and a name without `.db`.
- **The kind suite**: its `repository` leg, where `kube-e2e-app` builds
  against `kube-e2e-dep` from the instance repository
  (`tests/e2e/topologies/kube/run.sh:642-650`), then runs through the route,
  `receive` and the agent. The PR runs it with the `run-e2e-kube` label, and
  `test-e2e-hybrid.sh` once by hand.

No end-to-end suite runs the chroot worker through a dependency chain:
`test-e2e.sh`'s `hello` has no dependency from the instance repository.
`test-sandbox.sh` covers the script, and the worker's unit tests cover what
the worker hands it.

---

## Pull requests

Each one builds and passes its tests alone. The exclusive CA pin goes first,
as its own change.

1. **The route.** The server side, its tests, the OpenAPI path and
   `docs/docs/workers/protocol.md`. No worker calls it yet.
2. **The container workers.** `WorkerClient::repo_db`, the `RepoSection`
   method, the fetch in `job::prepare`, `BuildSpec::sync_db` with its sample,
   the agent's install, and the `test-build-agent.sh` legs. Docs: in
   `docs/docs/workers/docker.md` and `kubernetes.md`, that an agent override
   older than the worker fails builds that need a dependency from the
   instance repository.
3. **The chroot worker.** The fetch for the job and the reconcile, the
   config file and `AURCACHE_SYNC_DB`, the patch with `INTERFACE = "4"`, and
   the `test-sandbox.sh` checks. Docs: the bullet under "Limits" in
   `docs/docs/Configuration/pacman-repo.md` (`:315-316`) says what workers
   check, and that it takes a server and workers that both have this.

---

## Known limitations

- **The worker is the trust anchor.** The build trusts the database because
  the worker put it there. Nothing in the build checks it end to end, and a
  compromised worker could hand the build anything, as it can today.
- **Builds can still be failed.** An attacker on the path cannot swap a
  dependency, but can refuse it or serve other bytes, and the build fails.
  A checksum refusal is `Failed` and is not queued again.
- **An entry without `%SHA256SUM%` installs unchecked**, as under `Never`
  today. Only a database that something other than the server wrote can hold
  one.
- **An older worker or server keeps today's behaviour**, and neither end
  tells the other: the server cannot see which workers fetch the database.
- **A copy of the repository that lags the server.** A worker whose
  `AURCACHE_REPO_URL` points at a mirror or a cache gets a database that can
  list files that the copy does not have yet. Such a build fails, where today
  it would install an older version.
- **The official repositories stay unchecked.** The server's base
  configuration sets `SigLevel = Never` in `[options]`
  (`aurcache-utils/src/job_config.rs:75`). That is a wider gap, with
  concerns of its own (each builder image's keyring, Arch Linux ARM's keys,
  emulated builds), for a doc of its own.

**A later extension.** On a signing instance, the job could also carry the
instance key, and the build could require the database's signature
(`PackageNever DatabaseRequired TrustedOnly`), so that the build verifies the
database itself. That only adds to this design, and is not part of it.

---

## Alternatives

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

Not adopted: authenticating the transport protects every instance, has no
replay and no window, and changes nothing at start.

**Serving the packages over mTLS too.** The worker would proxy or fetch every
byte of every dependency. A Kubernetes pod is reachable only through `exec`,
so dependencies would stream through the API server. The only gain is that
the repository port could be closed to builds, and the checksums already make
what comes over it safe. Not adopted.

**Opening the worker listener to builds.** The build's `Server =` line would
point at the worker listener, with the CA in every build's trust store.
`POST /worker/register` answers without a client certificate
(`aurcache-api/src/worker.rs:277`, `init.rs:66`), so a build could file a
registration. The chroot worker's firewall opens each `Server =` line's
`host:port` to the whole build, matched by cgroup
(`aurcache-worker/src/build_firewall.rs:12-21`, `:29-35`), and the
Kubernetes worker's NetworkPolicy works by port and keeps builds off the
worker port (`kubernetes/kube-worker/networkpolicy.yaml:40-52`). Neither can
open it to pacman alone. Not adopted.

**A TLS listener for the repository.** It would avoid opening the worker
listener, at the cost of a new port, its certificate's names, the CA in
every build, and a rule for it in each policy. An `https` public URL with a
certificate that builds trust already offers that, and needs nothing from
AURCache. Not adopted.

**Advertising the route at registration.** `RegisterStatus` could say that
the server has the route, instead of the worker reading a 404. That is a
field, and state in the client, to learn what a 404 over the same mutual TLS
already says. Not adopted.

**The next agent interface.** The worker could write interface 2 into every
spec, so that an older agent refuses every build with a clear message. But
the Kubernetes worker refuses a pod whose agent speaks another interface
(`aurcache-worker-kube/src/transfer.rs:261-266`), so an agent image and its
worker would have to move together, and the fixtures would start again. It
serves one case, an agent override older than the worker, which already
fails closed. Not adopted; see the open questions.

---

## Open questions

- **Interface 1, or the next?** Under this design an older agent fails only
  the builds that need a dependency from the instance repository, with
  pacman's message about a missing database. Is that clear enough, or is a
  refusal of every build worth a new interface?
- **Should the server know which workers fetch the database?** A declaration
  in `RegisterRequest` (an optional field) would let the Workers page show
  it, or let a server refuse older workers. Not proposed here.
