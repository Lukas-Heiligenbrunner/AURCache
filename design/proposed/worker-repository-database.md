# The repository database in the job

Status: **Proposed** · Last updated: 2026-12-07

A build installs dependencies from the instance's own repository, over plain
HTTP and with `SigLevel = Never`. In this design the server sends that
repository's database with each job, over the worker protocol's mutual TLS,
and the worker installs it in the build as pacman's sync database. pacman
then checks every package from that repository against the checksum that the
database lists, so an attacker on the path to the repository can no longer
change what a build installs from it, signing or not, once the server and
the worker both have this.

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
  with `SigLevel = Never` (`aurcache-api/src/worker.rs:94-101`), and each
  worker appends it to every build's `pacman.conf`
  (`aurcache-worker-core/src/repo.rs:244`), after the official sections
  (`aurcache-utils/src/job_config.rs:73-81`). Its URL is plain HTTP unless
  `AURCACHE_PUBLIC_URL` is `https` (`worker.rs:77-88`), and `https` is no
  answer for compose and cluster workers: they reach the repository by an
  internal name that no public certificate covers, such as
  `http://aurcache:8081` (`compose/docker-compose.yaml:130`) or the server
  pod's nginx (`kubernetes/kube-worker/networkpolicy.yaml:40-52`).
- **The official repositories.** The server's base configuration sets
  `SigLevel = Never` in `[options]` (`job_config.rs:75`), and the mirrors are
  often plain HTTP: x86_64's ranking keeps them
  (`pacman-mirrors/src/benchmark.rs:51-54`), as does Arch Linux ARM's default
  mirrorlist.

So someone on the path between a worker and either source can serve another
dependency; on a compose or cluster deployment, most likely another container
on the same network, such as a hostile build. The build installs it as root,
and the server publishes whatever the build produced, signed if it signs.
Signing protects clients from that attacker, but not builds.

pacman takes a name from the first section that has it
(`lib/libalpm/deps.c:645-680`). So an attacker on a mirror path alone can also
replace a dependency from the instance repository, by adding an entry of the
same name to an official database such as `core.db`.

This design protects dependencies from the instance repository against an
attacker on the path to that repository, not against one on a mirror path.
That is the official packages' gap, and separate work closes it: an
`https`-only filter for mirror ranking (a small PR), and verifying the
official repositories in builds (a design of its own, with each builder
image's keyring, Arch Linux ARM's keys and emulated builds to settle).

## What pacman does with a sync database

The design rests on two behaviours, read in pacman's source. The tests below
prove each one.

1. **Each package is checked against the database's `%SHA256SUM%`, under
   `SigLevel = Never` too.** `_alpm_pkg_validate_internal` checks the
   checksum whenever it does not check a signature for the package
   (`lib/libalpm/be_package.c:303-327`). `Never` clears the package
   signature bit, and a section's `SigLevel` masks what `[options]` says
   (`src/pacman/conf.c:490-496`, merged at `:1420`). Every package of a
   transaction goes through that check before it is loaded
   (`lib/libalpm/sync.c:1027`), and `pacman -Sw` runs it before it returns
   (`sync.c:1275-1281`). A mismatch is `invalid or corrupted package
   (checksum)`. An entry without `%SHA256SUM%` is not checked at all
   (`be_package.c:318`); every entry that the server writes has one
   (`pacman-repo-utils/src/describe.rs:28`).
2. **A repository with `Usage = Search Install` is never refreshed, never
   upgraded from, and still installed from.** `alpm_db_update`, which `-Sy`
   calls, skips a database without `Sync` (`lib/libalpm/be_sync.c:174`,
   `:234`). Resolving a target or a dependency asks for `Install` or
   `Upgrade` (`lib/libalpm/deps.c:650`, `:680`). `alpm_sync_sysupgrade` skips
   a database without `Upgrade`, for literal upgrades and `replaces=` alike
   (`sync.c:229`). Under `DatabaseNever`, pacman neither downloads nor checks
   a database's `.sig` (`be_sync.c:108`, `:210`). When the database file is
   missing, pacman warns `database file for '<name>' does not exist`
   (`src/pacman/callback.c:348-353`), loading it fails
   (`be_sync.c:431-433`), and so does any install that needs one of its
   packages.

## Design

### Prerequisite: the worker trusts only its CA

The job protocol runs over TLS with the worker's client certificate, which
the server checks in the handshake (`aurcache-api/src/init.rs:66`) and the
worker routes require (`WorkerAuth`, `worker.rs:136-178`). But the worker's
clients add the pinned CA with reqwest's `add_root_certificate`
(`aurcache-worker-core/src/client.rs:268`, `:310`), which adds it to the
platform's roots, so whoever holds a publicly trusted certificate for the
name that the worker dials could answer the claim.
Lukas-Heiligenbrunner/AURCache#516 makes the pin exclusive, and goes first:
only with it is the job protocol closed to an attacker on the path.

### The protocol: two optional fields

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
    /// The database of the build's repository, for a worker that asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_db: Option<SyncDb>,
}

pub struct SyncDb {
    /// The `pacman.conf` section that it is the database of.
    pub repo: String,
    /// `<repo>.db.tar.gz` as published, in standard base64.
    pub archive_base64: String,
}
```

Both fields are optional, and an absent one means what it means today, so
protocol 1 allows them (`aurcache-common/src/worker.rs:15-16`).
`RegisterRequest` stays as it is: the claim tells the server which workers
want the database, as it already carries the required
`ClaimRequest::mirrorlist` (`worker.rs:220-224`). Each field gets a fixture
under `aurcache-common/tests/fixtures/worker-protocol/1/` and a line in
`docs/docs/workers/protocol.md`. `SyncDb::repo` names the section, so the
field carries over to `design/proposed/build-targets.md` and
`multiple-repositories.md`, where a job names its repository.

**Older peers.** An older server ignores `wants_sync_db` and sends no
`sync_db`. The worker then builds as today, and warns once per registration
that its builds install from the instance repository unchecked. An attacker
cannot strip the field: the answer comes over the same mutual TLS. An older
worker does not ask, and gets no database.

### The server

A new `Repository` method reads `<root>/<arch>/<name>.db.tar.gz`, and
`job_descriptor::descriptor` (`aurcache-utils/src/job_descriptor.rs:14-19`)
puts it in `sync_db` when the claim asks, beside the package row, settings
and mirrorlist file that it reads already. `repo` is the repository's name,
which `repo_template`'s section has too.

- **No lock.** The read must never take `Repository`'s lock, which a publish
  holds through its renames, and needs none: an update writes each database
  beside the old one and renames it over (`repository.rs:1039-1084`, `:1103`),
  so the open file is one whole database, as for `Repository::listed`
  (`aurcache-utils/src/repository.rs:684`) and the repository port
  (`aurcache-api/src/custom_file_server.rs:99`). A plan moves package files in
  before it renames the databases (`repository.rs:966-992`), so a database
  never lists a file that is not there yet.
- **A read failure is a descriptor failure.** The claim commits before the
  descriptor is built (`aurcache-api/src/worker.rs:414-427`), so a failed
  read ends as a failed settings read does today: the claim answers with an
  error, the build stays `ACTIVE` until its lease lapses, and the reaper then
  fails it and queues a fresh attempt within the retry budget
  (`aurcache-db/src/helpers/worker_jobs.rs:826-866`). `Repository::init`
  creates every platform's database at start (`repository.rs:595-599`), so
  an unreadable one means a broken repository, for clients too.
- **It lists every dependency of the build.** The claim wins only an
  `ENQUEUED` build (`worker_jobs.rs:370`), which is promoted only once
  `dependencies_satisfied` finds a `Successful` build of each dependency
  (`aurcache-db/src/helpers/builds.rs:93-117`). `settle` sets `Successful`
  (`aurcache-utils/src/publish.rs:363`, `:380-391`) after `Update::commit`
  returns, which is after the renames (`repository.rs:431-434`), and a
  publish retried after a failed rename runs `repo.recover` first
  (`publish.rs:49-56`).

**The size** grows linearly with the package count. This instance's own
repository, 380 packages and signed, has a 136 KB `repo.db`, 182 KB in
base64, carried once per claimed job; an idle claim is a `204`. The encoding
is the `base64` crate, which `aurcache-worker` and `pacman-repo-utils`
already use; `aurcache-utils` and the static agent gain it.

### The worker

The runner asks for the database when its executor installs one and the
worker has a repository section. A new `Executor` method says whether it
does (no by default), so the demo worker does not ask. With `job.sync_db`, a
new `RepoSection` method gives the build's section with one more line, and
the section that the client keeps stays as rendered
(`aurcache-worker-core/src/repo.rs:61-137`):

```
[repo]
SigLevel = Never
Usage = Search Install
Server = http://…/$arch
```

`SigLevel` stays `Never`: the database comes over an authenticated channel,
and each package is checked against it. Packages still come from the
`Server =` line, over plain HTTP. Leaving out `Sync` is what matters:
`pacman -Sy` then never replaces the database (behaviour 2). Leaving out
`Upgrade` is belt and braces, since both workers already upgrade the image
with a configuration that has no instance section (`repo.rs:262-270`,
`BuildSpec::pacman_upgrade_conf` at `aurcache-build-agent/src/spec.rs:31-33`).

The same method refuses a `repo` that is not the section's name or not one
path component. That is the one check of the name: both kinds of worker go
through it before anything is written, and the agent and the patched script
take the name as given. Under protocol 1 the section comes from the same
server's template, so a mismatch is practically impossible. It ends the job
as `Interrupted` before it starts, as does an archive that does not decode
(in the container workers, the agent's `Config` step,
`aurcache-worker-container/src/outcome.rs:102-105`). Neither is the
package's doing, so `Failed`, which is never queued again, would be wrong; a
retry can reach a worker that registered since, and `MAX_ATTEMPTS` bounds it.

The file goes in as `<DBPath>/sync/<repo>.db`, before pacman first runs in
the build. The container workers take `DBPath` from the build's own
configuration, so a `pacman_conf` with its own `DBPath` keeps working there.
The chroot worker keeps the fixed `/var/lib/pacman/`: host root writes the
file into the copy, where `DBPath = /../../x` would put it outside, and the
patched script's dependency check already assumes the default
(`patch-makechrootpkg.py:370`).

#### Container workers: Docker, Kubernetes, hybrid

- `BuildSpec` gains `sync_db: Option<SyncDb>`, the protocol's type, as
  `vcs_sources` reuses `JobVcsSource` (`aurcache-build-agent/src/spec.rs:7`),
  optional as `ssh` is (`spec.rs:44-46`). `spec::for_job`, which both workers
  call, copies it and takes the section with the `Usage` line
  (`aurcache-worker-container/src/spec.rs:22-59`).
- **In the spec, not as a third file.** The Docker worker writes the spec
  into the build's directory (`aurcache-worker-container/src/input.rs:14-19`),
  and the Kubernetes worker streams it through the existing `receive` exec
  (`input.rs:24-30`, `aurcache-worker-kube/src/transfer.rs:89-112`). A third
  input would change the hand-in stream, which is the next interface
  (`aurcache-build-agent/src/handin.rs:1-8`).
- The agent's `configure_pacman` (`agent/build/mod.rs:309-321`), in the root
  step, writes the job's `pacman.conf`, asks `pacman-conf DBPath`, and writes
  the decoded archive to `<DBPath>/sync/<repo>.db`. The `pacman -Sy` that
  follows skips it and syncs the other repositories (`:344-347`).
- **Interface 1 stays.** The field is optional, and
  `tests/fixtures/interface-1/spec.json` gains a sample that carries it. An
  agent older than its worker ignores the field, so a build that needs a
  dependency from the instance repository fails closed at its install
  (`Setup { Dependencies }`, so `Failed`), with pacman's missing-database
  warning in its log. Such an agent comes only from a deliberate pin (a
  `WORKER_BUILD_AGENT` override or a pinned agent image), and a docs line
  covers it.

#### The chroot worker

- **The reconcile reads the claim's database.** Before each build, the
  worker reconciles its shared package cache against `repo.db`
  (`aurcache-worker/src/job.rs:233-252`), which `RepoDbs` fetches over HTTP
  (`aurcache-worker/src/repo_db.rs:28-97`). With `job.sync_db` it parses the
  claim's bytes instead (`cache::parse_repo_db`, `cache.rs:1107`), so the
  cache and the build agree on one authenticated database; if they do not
  parse, the reconcile is skipped with a warning, never falling back to
  `RepoDbs`. With several jobs at once, a job claimed earlier reconciles
  against an older database, and can remove a newer file that another job
  has promoted since (`cache.rs:684-700`). That costs a download, never
  safety: pacman checks every file.
- **The promote keeps its HTTP fetch.** After the build, the worker checks
  what it promotes into the shared cache against a fresh `repo.db`
  (`job.rs:683`, `cache.rs:595`), a view fresher than the claim's. That fetch
  only decides what the cache keeps: a forged answer can drop a good file,
  which costs a download, or keep a stale one, which the next reconcile
  hashes again and pacman refuses at install, as today.
- `devtools::write_configs` (`devtools.rs:566-598`) writes the decoded
  archive into the job's config directory as `<repo>.db`, and the worker
  passes its path as `AURCACHE_SYNC_DB`, in `DEVTOOLS_ENV`
  (`devtools.rs:32-34`) and the script's `check_root` list
  (`patch-makechrootpkg.py:231-237`). The patched script installs it with the
  two configurations, before the `sync-databases` container and anything of
  the build's (`:283-308`), with
  `install -Dm644 "$AURCACHE_SYNC_DB" "$copydir/var/lib/pacman/sync/${AURCACHE_SYNC_DB##*/}"`,
  and refuses it without `AURCACHE_PACMAN_CONF`. The dependencies are then
  downloaded and installed against it (`:316-399`).
- **A moved `DBPath` is refused up front.** The chroot worker does not
  support a `DBPath` other than `/var/lib/pacman/` today, and with this
  design one would fail later, as a misleading missing database. So whenever
  it installs the job's configuration, the script reads `DBPath` with
  `pacman-conf`, as it reads `CacheDir` (`:292-293`), and dies with a message
  that names it. The chroot worker reports that exit as `Failed`
  (`aurcache-worker-core/src/report.rs:41-56`), which is honest: the setting
  is the package's or the operator's, and a retry would end the same way.
- `INTERFACE` becomes `"4"` in both places (`patch-makechrootpkg.py:59`,
  `aurcache-worker/src/build.rs:37`), and the worker refuses to start with a
  script of interface 3. `build-once` has no instance repository, and does
  not change.

## Timing

- **A dependency retired during the build.** Its file stays on disk until
  the sweep has found it unlisted for `RETIRED_PACKAGE_GRACE`, a day by
  default (`aurcache-scheduler/src/retired_packages.rs:16-18`). The database
  is read at the claim, so the time before the download grows by the source
  download, the image pull, the pod's scheduling or a refresh of the base
  chroot: minutes against a day. With a grace of minutes, a build can find a
  file gone, as a client can.
- **A dependency rebuilt under the same file name**, for example by a
  rebuild that keeps the version. The plan renames the new file over the old
  one (`repository.rs:966-980`), and a build whose database lists the old one
  downloads the new bytes, which pacman refuses. Today the window starts at
  the build's `pacman -Sy`, and with this design at the claim. The refusal is
  `Failed` and not queued again (`Setup { Dependencies }` in the container
  workers, `outcome.rs:90-101`; a non-zero exit in the chroot worker), and
  building again succeeds. `Interrupted` would fit better, since a later
  claim carries the new database, but telling a checksum refusal from a
  missing dependency takes matching pacman's message text, and the patched
  script reports only an exit code. For a window this rare, `Failed` stays.

## Tests

Regressions go into the existing suites.

- **Unit tests** in each crate: the fixtures, a claim with and without
  `wants_sync_db`, the runner's request and warning, the `RepoSection`
  method's line and refusals, `spec::for_job` and the interface sample, the
  reconcile's choice of database, and `INTERFACE` (`build.rs:225-229`),
  `DEVTOOLS_ENV` and `write_configs`.
- **`scripts/test-build-agent.sh`**: the repository that stands for
  AURCache's (`thief`, leg 2) is given to the build as `sync_db`. Leg 4,
  which runs leg 1 again in arm64 under emulation with no repository
  (`scripts/test-build-agent.sh:28-29`), gets one too. Three checks: the HTTP
  server's `repo.db` lists another version of the dependency, and the build
  installs the one that `sync_db` lists (behaviour 2); a dependency whose
  bytes differ from what `sync_db` describes ends in `Setup { Dependencies }`
  (behaviour 1, in a new leg that stops before makepkg); with a `DBPath` in
  the configuration, the file lands under it and the build installs from it.
- **`scripts/test-sandbox.sh`**: the patched script is run with
  `AURCACHE_SYNC_DB`, and its local repository (`file:///srv/aurcache`,
  `test-sandbox.sh:172`) gets the first two checks, the second failing at
  `pacman -Sw`. The script refuses `AURCACHE_SYNC_DB` alone, and a
  configuration whose `DBPath` is not the default, with a message naming it.
- **The kind suite**: its `repository` leg (`kube-e2e-app` against
  `kube-e2e-dep`, `tests/e2e/topologies/kube/run.sh:642-650`) then runs
  through the claim, `receive` and the agent. The PR runs it with the
  `run-e2e-kube` label, and `test-e2e-hybrid.sh` once by hand. No end-to-end
  suite runs the chroot worker through a dependency chain (`test-e2e.sh`'s
  `hello` has none), so `test-sandbox.sh` and unit tests cover it.

## Pull requests

Each one builds and passes its tests alone, after #516.

1. **The protocol fields and the server**, with the fixtures and
   `docs/docs/workers/protocol.md`. No worker asks yet.
2. **The container workers**: the `Executor` and `RepoSection` methods, the
   runner's request, `BuildSpec::sync_db` with its sample, the agent's
   install and the `test-build-agent.sh` legs. `docs/docs/workers/docker.md`
   and `kubernetes.md` say that an older pinned agent fails builds that need
   the instance repository.
3. **The chroot worker**: the reconcile, `AURCACHE_SYNC_DB`, the patch with
   `INTERFACE = "4"` and its `DBPath` check, and the `test-sandbox.sh`
   checks. The "Limits" bullet in `docs/docs/Configuration/pacman-repo.md`
   (`:315-316`) says what workers check and that it takes a server and a
   worker that both have this, and
   `docs/docs/workers/split-chroot.md` that a moved `DBPath` is refused.

## Known limitations

- **The official repositories stay open** to the same attacker, and through
  them an attacker on a mirror path can shadow a dependency from the instance
  repository ([The problem](#the-problem)).
- **The worker is the trust anchor.** Nothing in the build checks the
  database end to end, and a compromised worker could hand the build
  anything, as it can today.
- **Builds can still be failed**, by an attacker on the path who refuses a
  dependency or serves other bytes, or by a same-file-name rebuild; a
  checksum refusal is `Failed`, not queued again ([Timing](#timing)).
- **An entry without `%SHA256SUM%` installs unchecked**, as under `Never`
  today; only a database that the server did not write can have such an
  entry.
- **An older worker or server keeps today's behaviour.** The server sees
  which workers ask for the database, but not whether an older, pinned agent
  installed it; such an agent fails builds that need the instance
  repository, rather than installing from it unchecked.
- **The chroot worker refuses a moved `DBPath`**, which it never supported.
- **A copy of the repository that lags the server.** A worker whose
  `AURCACHE_REPO_URL` points at a mirror or a cache gets a database that can
  list files that the copy does not have yet. Such a build fails, where today
  it would install an older version.

## Alternatives

**A separate route on the worker listener**, `GET /api/worker/repo/<arch>/db`
after the claim. It costs a second request per job with its own failure
path, and a rule to tell an older server's `404` from any other failure. The
claim already returns the job over the same channel, and an optional field
there needs neither. Not adopted.

**Only the database's SHA-256 in the job**, with the worker fetching the
database over HTTP and checking it. `repo.db` changes with nearly every
publish, so the fetch races the claim, unless the server also serves each
database by its digest. Not adopted: the whole database is a few hundred KB.

**Requiring the database's signature**, with the instance key (`repo_key`)
in the job and `PackageNever DatabaseRequired TrustedOnly` on the section.
It protects only instances that sign (`AURCACHE_SIGN` is opt-in), and does
not stop replay: pacman checks that a signature is trusted, not that the
database is the latest. A database and its signature are two requests, which
can straddle the two renames, and the server would have to sign every
unsigned database at start, which could stop a server that runs today. Not
adopted.

**Authenticating the packages' transport too**: serving them over the
worker protocol, which sends every byte of every dependency through the
worker, and a Kubernetes pod's through the API server, since `exec` is the
only way in; opening the worker listener to builds, where registration
answers without a client certificate (`aurcache-api/src/worker.rs:277`,
`init.rs:66`) and neither the chroot worker's firewall
(`aurcache-worker/src/build_firewall.rs:12-21`) nor the Kubernetes
NetworkPolicy (`kubernetes/kube-worker/networkpolicy.yaml:40-52`) can open
the port to pacman alone; or a TLS listener for the repository, with a new
port, its certificate's names, the CA in every build and a rule in each
policy. Each adds ports, certificates and policies, or every byte through
the worker, to protect what the checksums in the database already protect.
Not adopted.
