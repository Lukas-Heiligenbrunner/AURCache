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
  `pacman.conf` (`aurcache-worker-core/src/repo.rs:244`), after the official
  sections (`aurcache-utils/src/job_config.rs:73-81`). It points where
  `AURCACHE_PUBLIC_URL` says, which is plain HTTP unless the operator gives an
  `https` URL (`worker.rs:77-88`). An `https` URL is no answer for compose
  and cluster workers: they reach the repository by an internal name that no
  publicly trusted certificate covers, such as `AURCACHE_REPO_URL=http://aurcache:8081`
  (`compose/docker-compose.yaml:130`) or the server pod's nginx on port 80
  (`kubernetes/kube-worker/networkpolicy.yaml:40-52`).
- **The official repositories.** The server's base configuration sets
  `SigLevel = Never` in `[options]` (`job_config.rs:75`). For x86_64, mirror
  ranking keeps plain-HTTP mirrors (`pacman-mirrors/src/benchmark.rs:51-54`).
  Other architectures use a configured mirrorlist or the builder image's
  (`aurcache-scheduler/src/mirrorlist.rs:9-11`), and Arch Linux ARM's default
  mirrorlist is plain HTTP.

So someone on the path between a worker and either source can serve another
dependency. The build installs it as root, and the server then publishes
whatever the build produced, signed if the server signs. Signing protects
clients from that attacker, but not builds.

With #516 ([below](#prerequisite-the-worker-trusts-only-its-ca)), the job
protocol is closed to that attacker. It runs over TLS with the worker's client
certificate, which the server checks in the handshake
(`aurcache-api/src/init.rs:66`) and the worker routes require (`WorkerAuth`,
`worker.rs:136-178`).

pacman looks a name up in the sections in order, and takes it from the first
one that has it (`lib/libalpm/deps.c:645-680`). So an attacker on a mirror path
alone can also replace a dependency from the instance repository, by adding an
entry of the same name to an official database such as `core.db`, which
nothing authenticates.

This design protects dependencies from the instance repository against an
attacker on the path to that repository, not against one on a mirror path.
That second gap is the official packages' gap, and separate work closes it:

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
   upgrades and `replaces=` alike (`sync.c:229`). Under `DatabaseNever`,
   pacman neither downloads nor checks a database's `.sig` (`be_sync.c:108`,
   `:210`). When the database file is missing, the repository is empty:
   pacman warns `database file for '<name>' does not exist`
   (`src/pacman/callback.c:348-353`), loading the database fails
   (`be_sync.c:431-433`), and so does any install that needs one of its
   packages.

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
    /// `<repo>.db.tar.gz` as published, in standard base64.
    pub archive_base64: String,
}
```

Both fields are optional, and an absent one means what it means today, so
protocol 1 allows them (`aurcache-common/src/worker.rs:15-16`). The mirrorlist
already rides the claim the same way (`worker.rs:182-194`, `:257`). Each field
gets a fixture under `aurcache-common/tests/fixtures/worker-protocol/1/` and a
line in `docs/docs/workers/protocol.md`. `RegisterRequest` stays as it is: the
claim already tells the server which workers want the database.

`SyncDb::repo` names the section, so the field carries over to
`design/proposed/build-targets.md` and `multiple-repositories.md`: under
protocol 1 it is the first repository's database for `job.arch`, and once the
job carries a `JobRepository`, it is that repository's, with `repo` equal to
its `name`.

### The server

A new `Repository` method reads `<root>/<arch>/<name>.db.tar.gz`, and
`job_descriptor::descriptor` (`aurcache-utils/src/job_descriptor.rs:14`) puts
it in `sync_db` when the claim asks. `repo` is the repository's name, the same
name that `repo_template`'s section has.

- **No lock.** The method opens the published file, as `Repository::listed`
  does (`aurcache-utils/src/repository.rs:684`) and as the repository port
  does (`aurcache-api/src/custom_file_server.rs:99`). An update writes each
  database beside the old one and renames it over (`repository.rs:1039-1084`,
  `:1103`), so the open file is one whole database, old or new. A plan moves
  package files in before it renames the databases (`repository.rs:966-992`),
  so a database never lists a file that is not there yet.
- **Read before the claim commits.** `worker_jobs::claim_job`
  (`aurcache-db/src/helpers/worker_jobs.rs:294-382`) takes a callback that
  runs on the build it won, inside its transaction, just before the commit
  (`:378-379`), generic over what it returns because `aurcache-db` sits below
  `Repository`. The API passes one that reads the database when the claim
  asks. A failure to read rolls the claim back: nothing is claimed, no
  attempt is spent, the build stays `ENQUEUED`, and the worker logs the
  failed claim and asks again after its poll interval
  (`aurcache-worker-core/src/runner.rs:329-333`). `Repository::init` creates
  a database for every platform at start (`repository.rs:595-599`), so an
  unreadable one means a broken repository, for clients too. The cost is one
  file read under SQLite's write lock.
- **It lists every dependency of the build.** The claim wins only a build
  that is `ENQUEUED` (`worker_jobs.rs:370`), and a build is promoted only
  after its dependencies are published, their files and databases renamed
  into place (`aurcache-utils/src/publish.rs:115-127`).

**The size** grows linearly with the package count. This instance's own
repository, 380 packages and signed, has a 136 KB `repo.db`, which is 182 KB
in base64. Each claimed job carries that much more JSON, once. An idle claim
is a `204` and carries nothing. The encoding is the `base64` crate, which
`aurcache-worker` and `pacman-repo-utils` already use. The static agent has no
base64 dependency today, and gains this one.

### Older peers

- **An older server** ignores `wants_sync_db` and sends no `sync_db`. The
  worker then builds as it does today: the section as rendered, synced over
  HTTP. An attacker on the path cannot strip the field, because the answer
  comes over the same mutual TLS, from a server certificate that the
  worker's pinned CA issued. A worker that asked and gets a job without
  `sync_db` logs a warning once per registration, so that the operator sees
  that its builds install from the instance repository unchecked.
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

The section that the client keeps stays as rendered
(`aurcache-worker-core/src/repo.rs:61-137`). Without a database, nothing
changes.

The same method refuses a database whose `repo` is not one path component or
not the section's name, and the worker then ends the job as `Interrupted`
before it starts. So does an archive that does not decode: in the container
workers that is the agent's `Config` step, which is `Interrupted` too
(`aurcache-worker-container/src/outcome.rs:102-105`). Neither is the
package's doing, so `Failed`, which is never queued again, would be wrong. A
retry can reach a worker that registered since, and `MAX_ATTEMPTS` bounds
the retries.

`SigLevel` stays `Never`: the database comes over an authenticated channel,
and each package is checked against it. Packages still come from the
`Server =` line, over plain HTTP. Leaving out `Sync` is what matters:
`pacman -Sy` then never replaces the database (behaviour 2). Leaving out
`Upgrade` is belt and braces, since both workers already upgrade the image
with a configuration that has no instance section (`repo.rs:262-270`,
`BuildSpec::pacman_upgrade_conf` at `aurcache-build-agent/src/spec.rs:31-33`).

**The database goes in at `/var/lib/pacman/sync/<repo>.db`**, in the build's
root, before pacman first runs there. Both kinds of worker use that fixed
path and never read `DBPath` from the build's `pacman.conf`, which comes
from the job. In the chroot worker the copy runs as root on the host, so
`DBPath = /../../x` would put the file outside the build's root, and the
patched script's own dependency check already reads the fixed path
(`patch-makechrootpkg.py:370`). For the container workers it is a new
restriction: a `pacman_conf` with its own `DBPath` works there today. With
one, the staged file goes unread, and a build that needs a dependency from
the instance repository fails with pacman's missing-database message.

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
  `repo` is one path component (`is_one_name`, `:211`), decodes the archive
  and writes it to `/var/lib/pacman/sync/<repo>.db`. The `pacman -Sy` that
  follows skips it and syncs the other repositories (`:344-347`).
- **Interface 1 stays.** The field is optional, and a sample that carries it
  is appended to `tests/fixtures/interface-1/spec.json`, as the `ssh` sample
  was. An agent older than its worker ignores the field, so a build that
  needs a dependency from the instance repository fails at its install
  (`Setup { Dependencies }`, so `Failed`), with pacman's
  `database file for 'repo' does not exist` in its log: it fails closed.
  Such an agent comes only from a deliberate pin, a `WORKER_BUILD_AGENT`
  override or a pinned agent image (the Kubernetes manifest runs the
  dispatcher's own image, pulled `Always`, `kubernetes/kube-worker/worker.yaml:65-66`,
  `:96-97`), and a docs line covers it.

#### The chroot worker

- **The reconcile reads the claim's database.** Before each build, the
  worker reconciles its shared package cache against `repo.db`
  (`aurcache-worker/src/job.rs:237`), which `RepoDbs` fetches over HTTP and
  keeps parsed, by URL, to replay on a `304` (`aurcache-worker/src/repo_db.rs:28-97`).
  With `job.sync_db`, the reconcile parses the claim's bytes instead
  (`cache::parse_repo_db`, `cache.rs:1107`), so the cache and the build agree
  on one authenticated database. If they do not parse, the reconcile is
  skipped with a warning, as for a fetched database today (`job.rs:233-252`).
  It never falls back to `RepoDbs` then, and pacman, which reads the same
  file, decides the build. Without `sync_db`, the reconcile uses `RepoDbs` as
  today.
- **The promote keeps its HTTP fetch.** After the build, the worker checks
  what it promotes into the shared cache against a fresh `repo.db`
  (`job.rs:683`, `cache.rs:595`), so that it does not restore bytes that a
  rebuild has replaced since the claim; the claim's database cannot give that
  fresher view. That fetch only decides what the cache keeps: a forged answer
  can drop a good file, which costs a download, or keep a stale one. The
  next reconcile hashes again any file whose recorded checksum differs from
  its own claim's database (`cache.rs:684-700`), and pacman refuses a stale
  file at install, as today.
- `devtools::write_configs` (`devtools.rs:566-598`) writes the decoded
  archive into the job's config directory as `<repo>.db`, beside the two
  `pacman.conf` files, and writes the build's with the section from the
  `RepoSection` method. The worker passes the file's path as
  `AURCACHE_SYNC_DB`, which goes into `DEVTOOLS_ENV` (`devtools.rs:32-34`) and
  into the script's `check_root` list (`patch-makechrootpkg.py:231-237`).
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

---

## What it closes

- **The instance-repository path**, on every instance, signing or not, once
  its server and its workers both have this. An attacker on the path between
  a worker and the instance repository cannot change what a build installs
  from it: pacman refuses any other bytes for an entry with a checksum. An
  attacker on a mirror path still can ([The problem](#the-problem)).
- **No replay.** The database comes from the server itself, with the job, so
  nobody can serve an older one in its place.
- **Large packages are unaffected.** They still come from the repository
  port, or whatever serves it. Only the database travels in the job.

---

## Timing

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
  from the build's `pacman -Sy` to the download. It now starts at the claim,
  so it grows by the same minutes. The refusal is `Setup { Dependencies }`,
  so `Failed`, and the build is not queued again. Building it again succeeds.

---

## Tests

Regressions go into the existing suites.

- **Protocol** (`aurcache-common`): the two new fixtures parse, and the
  existing ones still parse, without a database.
- **Server** (`aurcache-db`, `aurcache-utils`, `aurcache-api`): a claim that
  asks gets the platform's current database under the repository's name, and
  one that does not ask gets none. A callback that fails leaves the build
  `ENQUEUED`, unclaimed.
- **Worker core**: the runner asks only when the executor installs the
  database and there is a section, and warns once when a job that it asked
  for comes without one. The `RepoSection` method adds the `Usage` line,
  leaves the name, `SigLevel` and `Server` alone, and refuses a `repo` that
  is another section's name or not one path component.
- **Container workers**: `spec::for_job` with a database gives `sync_db` and
  the `Usage` line, and without one the spec of today. The agent's
  `configure_pacman` writes the decoded archive at the fixed path, and
  refuses a `repo` that is not one path component. `tests/interface.rs` reads
  the new sample.
- **Chroot worker**: the reconcile uses the claim's database when there is
  one, and `RepoDbs` otherwise. `INTERFACE` is `"4"` in both places
  (`build.rs:225-229` checks that they agree), `DEVTOOLS_ENV` carries
  `AURCACHE_SYNC_DB`, and `write_configs` writes the file and the line.
- **`scripts/test-build-agent.sh`**: the repository that stands for
  AURCache's (`thief`, leg 2) is given to the build as `sync_db`, and leg 4
  (arm64 under emulation) gets the same. Three checks: the HTTP server's
  `repo.db` lists another version of the dependency, and the build installs
  the one that `sync_db` lists (behaviour 2); a dependency whose bytes differ
  from what `sync_db` describes ends in `Setup { Dependencies }`
  (behaviour 1, in a new leg that stops before makepkg); a `DBPath` in the
  configuration does not move the staged file.
- **`scripts/test-sandbox.sh`**: the patched script is run with
  `AURCACHE_SYNC_DB`, and its local repository (`file:///srv/aurcache`,
  `test-sandbox.sh:172`) gets the same three checks, the second failing at
  `pacman -Sw`. The script also refuses `AURCACHE_SYNC_DB` alone, and a name
  without `.db`.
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
   `JobDescriptor::sync_db`, the claim's callback, the `Repository` method,
   the fixtures and `docs/docs/workers/protocol.md`. No worker asks yet.
2. **The container workers.** The `Executor` method and the runner's
   request, the `RepoSection` method, `BuildSpec::sync_db` with its sample,
   the agent's install, and the `test-build-agent.sh` legs. Docs: in
   `docs/docs/workers/docker.md` and `kubernetes.md`, that an agent older
   than its worker (a `WORKER_BUILD_AGENT` override, a pinned agent image)
   fails builds that need a dependency from the instance repository, and that
   a `DBPath` in a package's `pacman_conf` is not supported.
3. **The chroot worker.** The reconcile on the claim's database, the config
   file and `AURCACHE_SYNC_DB`, the patch with `INTERFACE = "4"`, and the
   `test-sandbox.sh` checks. Docs: the bullet under "Limits" in
   `docs/docs/Configuration/pacman-repo.md` (`:315-316`) says what workers
   check, that it takes a server and workers that both have this, and that
   the official repositories stay unchecked.

---

## Known limitations

- **The official repositories stay open** to the same attacker, and through
  them an attacker on a mirror path can shadow a dependency from the instance
  repository ([The problem](#the-problem)).
- **The worker is the trust anchor.** The build trusts the database because
  the worker put it there. Nothing in the build checks it end to end, and a
  compromised worker could hand the build anything, as it can today. On a
  signing instance, the job could later also carry the instance key, so that
  the build checks the database's signature itself; that only adds to this
  design.
- **Builds can still be failed.** An attacker on the path cannot swap a
  dependency from the instance repository, but can refuse it or serve other
  bytes, and the build fails. A checksum refusal is `Failed` and is not
  queued again.
- **An entry without `%SHA256SUM%` installs unchecked**, as under `Never`
  today. Every entry that the server writes has one, so only a database that
  something other than the server wrote can have such an entry.
- **An older worker or server keeps today's behaviour.** The server sees
  which workers ask for the database, but not whether an older, pinned agent
  installed it.
- **A package's own `DBPath`** is no longer supported in container workers
  ([The worker](#the-worker)).
- **A copy of the repository that lags the server.** A worker whose
  `AURCACHE_REPO_URL` points at a mirror or a cache gets a database that can
  list files that the copy does not have yet. Such a build fails, where today
  it would install an older version.

---

## Alternatives

**Reading the database after the claim commits**, as the rest of the
descriptor is. A read failure then leaves an `ACTIVE` build that no worker
runs: it spends an attempt and holds a worker slot until its lease lapses
(`worker_jobs.rs:217`), and a lasting failure fails that platform's builds on
asking workers after `MAX_ATTEMPTS`. Reading inside the claim costs one
callback and claims nothing on a failure. Not adopted.

**A separate route on the worker listener.** `GET /api/worker/repo/<arch>/db`,
fetched after the claim. It costs a second request per job and its failure
path, and a rule to tell an older server's `404` from any other failure, so
the route could never answer `404` itself. The claim already returns the job
over the same channel, and an optional field there needs neither. Not
adopted.

**Only the database's SHA-256 in the job**, with the worker fetching the
database over HTTP and checking it. `repo.db` changes with nearly every
publish, so the fetch races the claim and fails whenever a publish lands in
between, unless the server also serves each database by its digest. Not
adopted: the whole database is a few hundred KB, once per job.

**Requiring the database's signature.** The job would carry the instance key
(`repo_key`), each build would import it and sign it locally in a keyring of
its own, and the section would require
`PackageNever DatabaseRequired TrustedOnly`. It protects only instances that
sign, and `AURCACHE_SIGN` is opt-in. It does not stop replay: pacman checks
that a signature is trusted, not that the database is the latest. pacman
fetches a database and its signature in two requests, which can straddle the
two renames. And the server would have to sign every unsigned database at
start, which could stop a server that runs today. Not adopted.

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
the CA in every build and a rule in each policy, to protect what the
checksums in the database already protect. Not adopted.
