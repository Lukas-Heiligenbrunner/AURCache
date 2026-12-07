# Workers verifying the repository's signatures

Status: **Proposed** · Last updated: 2026-12-07

Upstream issue: Lukas-Heiligenbrunner/AURCache#274 ("Feature: Signed packages &
repo"). Signing itself is in `design/in-progress/signed-repository.md`. This
doc covers the part of it that concerns workers.

A build installs its dependencies from the instance's own repository, and
every worker does that with `SigLevel = Never`. This doc makes workers require
the instance's signature on that repository's databases. pacman then checks
each package against the checksum that the signed database lists for it.

Code is cited from upstream/master at `47e5e1c9`, and pacman from git
`a6f7467d`.

---

## The gap

- The server renders the `[repo]` section for workers with
  `SigLevel = Never` (`backend/aurcache-api/src/worker.rs:94-101`) and sends
  it with every registration (`worker.rs:352`). Each worker appends it to the
  `pacman.conf` of every build (`backend/aurcache-worker-core/src/repo.rs:244`).
- The section points where `AURCACHE_PUBLIC_URL` says, which is plain HTTP
  unless the operator says otherwise (`worker.rs:77-87`). An `https` URL with
  a certificate that the builds trust already closes the transport part of
  this gap.
- The job protocol runs over TLS, with the worker's client certificate
  (`aurcache-worker-core/src/client.rs:290-330`). The server checks that
  certificate in the TLS handshake (`aurcache-api/src/init.rs:66`,
  `MutualTls … mandatory(false)`), and the worker routes require it through
  the `WorkerAuth` guard (`aurcache-api/src/worker.rs:136-178`). So nobody
  can pass a worker's requests on to the server without the worker's private
  key. The worker checks the server's certificate against the CA that it
  pinned, and against the platform's roots too
  ([Out of scope](#out-of-scope), "The worker's TLS roots").

So, over plain HTTP, someone on the path between a worker and the repository
can serve another `repo.db` and another dependency. The build installs that
dependency as root before makepkg runs, and the server then signs whatever
the build produced. Signing protects clients from that attacker, but not the
builds.

---

## How each worker installs from the repository

### The chroot worker

- For each job, the worker writes two `pacman.conf` files into the job's
  config directory: the job's own with the `[repo]` section appended, and the
  job's own alone (`aurcache-worker/src/devtools.rs:566-600`, called from
  `job.rs:273`). It hands both to the patched `makechrootpkg`
  (`aurcache-build`) as `AURCACHE_PACMAN_CONF` and `AURCACHE_UPGRADE_CONF`
  (`devtools.rs:538-556`, `job.rs:1053`). sudo keeps them because
  `DEVTOOLS_ENV` lists them (`devtools.rs:32-34`).
- The patched script installs both files into the build's copy of the base
  chroot, syncs every database with `pacman -Sy`, and upgrades without the
  instance repository (`packaging/patch-makechrootpkg.py:239-315`). It then
  downloads the dependencies with `pacman -Sw`, and installs them with
  `pacman -S` under `aurcache-sandbox offline` (`:316-399`). That sandbox's
  Landlock rules forbid connecting to a socket by path
  (`aurcache-sandbox/src/offline.rs:23-26`). `stage_build_deps` (`job.rs:740`)
  only decides which dependencies those are, from the `.SRCINFO`. It never
  runs pacman.
- Every container up to and including the dependency install starts through
  devtools' `arch-nspawn` (`patch-makechrootpkg.py:380-395`); the later ones
  start through the script's own wrapper (`:543-575`). At every call,
  `arch-nspawn` imports the host's pacman keyring into the copy's keyring:
  the public keys with their local signatures, and the ownertrust
  (devtools 1.5.3, `copy_hostconf`, `/usr/bin/arch-nspawn:106-108`). The
  import adds keys and removes none.
- The base chroot's keyring is a copy of the worker host's, made whole by
  `mkarchroot`, private master key included (`/usr/bin/mkarchroot:94` runs
  `pacstrap` without `-G`; arch-install-scripts 32, `/usr/bin/pacstrap:208-214`).
  The worker image makes a master key at start for that reason
  (`docker/worker-entrypoint.sh:48-54`).
- The copy is made for one build and thrown away after it.
- The script answers `--interface` with `INTERFACE = "3"`
  (`patch-makechrootpkg.py:59`). The worker refuses to start unless that
  equals `aurcache_worker::build::INTERFACE` (`build.rs:37-66`).
- A failure of the script, at sync or anywhere else, ends the build as
  `Failed` with the script's exit status. Its messages are in the build log.
- The worker also fetches `repo.db` itself, to reconcile its shared package
  cache (`repo_db.rs`, `cache.rs:595`, `cache.rs:684`).
- `build-once` uses the host's own `pacman.conf` and no server
  (`oneshot.rs:27-44`). It has no instance repository to verify, and nothing
  here changes it.

### The container workers: Docker, Kubernetes, hybrid

- The Docker worker (`aurcache-worker-docker/src/executor.rs:218`) and the
  Kubernetes worker (`aurcache-worker-kube/src/executor.rs:458`) both turn a
  job into the agent's `BuildSpec` through
  `aurcache_worker_container::spec::for_job`, which appends the `[repo]`
  section (`aurcache-worker-container/src/spec.rs:51`). The hybrid image runs
  the Docker worker (`docker/hybrid-entrypoint.sh:155`).
- The agent's root step writes that `pacman.conf` and runs
  `pacman-key --init` (`aurcache-build-agent/src/agent/build/mod.rs:228-230`).
  It then syncs once with `pacman -Sy`, which reads every repository, the
  instance's included, and upgrades with `pacman -Su` against a configuration
  without the instance repository (`mod.rs:232`, `:344-347`). It installs the
  dependencies as root later, once the build user has printed the `.SRCINFO`
  (`mod.rs:267`).
- The container is made for one build.
- A root step that fails ends as `Ended::Setup { step, message }`
  (`aurcache-build-agent/src/report.rs:62-83`). The worker reports
  `SetupStep::Dependencies` as `Failed`, and every other step as
  `Interrupted`, with the step and the message as the reason
  (`aurcache-worker-container/src/outcome.rs:67-107`). The server queues an
  `Interrupted` build again, up to `MAX_ATTEMPTS` times
  (`aurcache-utils/src/worker_complete.rs:516-522`).
- The agent can come from a different build than the worker:
  `WORKER_BUILD_AGENT`, and the image that `WORKER_KUBE_AGENT_IMAGE` names
  (`aurcache-worker-kube/src/config.rs:128`). Within interface 1, `BuildSpec`
  only gains optional fields (`aurcache-build-agent/src/spec.rs:1-12`).

### The server

- The key is loaded at start, and a key that does not load stops the server
  (`aurcache/src/main.rs:128-129`). `Repository::with_key` puts it in before
  the repository is shared (`main.rs:138-141`, `repository.rs:525-531`), and
  nothing replaces it. So the key, and whether the repository signs at all,
  never change while the server runs.
- A restore that brings another key writes the key's file, and the server
  signs with it from its next start (`aurcache-common/src/api/dump.rs:414-418`).
- Then `repo.recover` finishes an update that a restart interrupted. Its
  failure is logged and the server goes on (`main.rs:142-146`).
  `repo.init` creates the databases of a platform that has none, unsigned,
  and links or removes the databases' signatures. Its failure stops the
  server (`:147-150`). It is synchronous, and takes no database connection
  (`aurcache-utils/src/repository.rs:569-600`). The listeners start later
  (`main.rs:211-218`).
- Every update signs the databases that it writes: `commit` hands the key to
  the staging (`aurcache-utils/src/repository.rs:375`), which signs each
  database beside it (`:1077-1084`). `Update::rewrite_databases` makes an
  update write a platform's databases as they are (`:316-318`).
  `Repository::begin` takes the lock and first finishes a pending update
  (`:787-797`, `:809-817`). A plan renames each database, then its
  signature (`:1021-1028`).
- `Repository::databases_signed` (`repository.rs:719-741`) tells whether both
  of a platform's databases carry a valid signature by the current key.
- Every entry that the server writes has a `%SHA256SUM%`
  (`PackageEntry::sha256sum`, `pacman-repo-utils/src/describe.rs:28`). An
  entry without one can only be left from a database that something else
  wrote.
- The backfill (`aurcache-utils/src/signing.rs:145-167`) goes through each
  platform in turn: first it signs the packages, then it rewrites the
  databases when `databases_signed` says that they are not signed
  (`:160-164`). It reports an entry without `%SHA256SUM%` as
  `Unsignable::NoChecksum` (`:272-274`). That entry, or a file that cannot be
  read as a package (`NotAPackage`), keeps the backfill incomplete until its
  package is rebuilt (`:104-108`). The job then runs again, with waits that
  double up to an hour (`aurcache-scheduler/src/signing_backfill.rs:22-25`).
  A complete run sets `Repository`'s `complete` flag and ends the job
  (`signing_backfill.rs:42-46`). `GET /repo/signing` reports `backfilling` as
  the flag's negation (`repository.rs:74-81`, `:549-563`).
- Protocol agreements are kept in memory (`worker.rs:110`). After a restart,
  the server answers each worker's next request with `428`; the worker
  registers again and sends the request once more (`client.rs:403-432`).
  `register` updates the lease timing that the client keeps, but not its
  `[repo]` section, which is fixed when the client is built
  (`client.rs:290-330`, `:341-367`).

---

## Design

### 1. The key comes with each job

`JobDescriptor` gains one optional field:

```rust
/// The key that signs the instance repository's databases. Absent when the
/// repository does not sign.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub repo_key: Option<TrustedKey>,

pub struct TrustedKey {
    /// 40 uppercase hex digits, as `pacman-key --lsign-key` takes it.
    pub fingerprint: String,
    /// The public key, armored, as `GET /api/repo/key` serves it.
    pub armored: String,
}
```

`TrustedKey` derives what `JobVcsSource` does
(`aurcache-common/src/worker.rs:299-300`):
`#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]` and
`#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]`. `BuildSpec`
holds it too, and derives `PartialEq` (`aurcache-build-agent/src/spec.rs:14`).

It is `TrustedKey` and not `RepoKey`, which the CLI already uses for the key
as a client learns of it, with its URL (`aurcache-cli/src/repo.rs:49`).

On the server, `claim_job` (`worker.rs:405`) asks a new
`Repository::trusted_key() -> Option<TrustedKey>`: the key while the
repository signs, from `InstanceKey::fingerprint` and `public_key`
(`aurcache-signing/src/lib.rs:411-423`), and `None` otherwise.
`job_descriptor::descriptor` (`aurcache-utils/src/job_descriptor.rs:14`)
takes the answer as an argument and copies it into the job.

**Per job.** The answer does not change while the server runs
([section 3](#3-siglevel-and-when-a-job-carries-the-key)). It still comes
with each job, so that the worker keeps no state for it and each build gets
it with the rest of its configuration. A claim happens once per build; an
idle poll is a `204` with no body (`worker.rs:385-389`).

**The whole key, with its fingerprint.** The worker needs the key itself to
import it, and the job is the one authenticated channel that it has to the
server. The fingerprint is what `--lsign-key` takes; sending it saves the
worker an OpenPGP parser. If the armored key does not hold that fingerprint,
`--lsign-key` fails, and the build with it.

**The protocol.** An optional field from the server is allowed within
protocol 1 (`aurcache-common/src/worker.rs:13-22`), so `PROTOCOLS` stays
`1..=1` (`worker.rs:44`).

| Worker | Server | What the build uses |
|---|---|---|
| new | old | No `repo_key`: `SigLevel = Never`, as today. |
| old | new | The field is ignored, since no receiver denies unknown fields: `Never`, as today. The server cannot tell. |
| new | new, not signing | No `repo_key`: `Never`. |
| new | new, signing | The database's signature required, with the key trusted. |

### 2. Where the key is trusted

pacman has one keyring per configuration (`GPGDir`, in `[options]`), not one
per repository. So the key cannot be trusted for the instance repository
alone. It is added and locally signed in a keyring that belongs to one build
and is thrown away with it:

- **Container workers.** `BuildSpec` gains `repo_key: Option<TrustedKey>`
  with `#[serde(default, skip_serializing_if = "Option::is_none")]`, as
  `ssh` has (`aurcache-build-agent/src/spec.rs:45-46`). So
  `fixtures/interface-1/spec.json` encodes back unchanged, and interface 1
  stays (see [Alternatives](#alternatives)). `spec::for_job` copies the key
  from the job. In the root step, right after `pacman-key --init` and before
  `pacman -Sy` (`mod.rs:230-232`), the agent writes the armored key to
  `/etc/aurcache/repo-key.asc`, beside the upgrade's configuration
  (`mod.rs:68`). It then runs `pacman-key --add` on that file and
  `pacman-key --lsign-key <fingerprint>`. A failure is `SetupStep::Keyring`.
  When the spec carries a key, `upgrade()` (`mod.rs:344-347`) runs
  `pacman -Sy` a second time if the first fails, as the chroot script does
  ([section 4](#4-failures)).
- **The chroot worker.** The worker writes the armored key into the job's
  config directory, beside the two `pacman.conf` files. It passes its path as
  `AURCACHE_REPO_KEY` and the fingerprint as `AURCACHE_REPO_FINGERPRINT`;
  both go into `DEVTOOLS_ENV` and into the script's `check_root` list
  (`patch-makechrootpkg.py:231-237`). When they are set, the patch that
  installs the configurations and syncs the databases (`:283-307`) changes
  in three ways:
  - The script first checks that `AURCACHE_REPO_FINGERPRINT` is exactly 40
    uppercase hex digits (`[[ $AURCACHE_REPO_FINGERPRINT =~ ^[0-9A-F]{40}$ ]]`),
    and refuses otherwise. So a value from the server reaches no command line
    unchecked.
  - It installs the key into the copy at `/etc/aurcache/repo-key.asc`, the
    path that the agent uses, as it installs the two configurations
    (`install -Dm644`, `:286-289`), before anything runs in the copy.
  - The `sync-databases` container runs a shell instead of `pacman -Sy`
    alone, with the fingerprint as its first argument:
    `bash -c '…' _ "$AURCACHE_REPO_FINGERPRINT"`. `arch-nspawn` hands what
    follows the directory to `systemd-nspawn` (`/usr/bin/arch-nspawn:155`),
    which passes the arguments after the command on to it. The shell runs
    `pacman-key --init`, `pacman-key --add /etc/aurcache/repo-key.asc`,
    `pacman-key --lsign-key "$1"`, then `pacman -Sy`, tried twice
    ([section 4](#4-failures)). `--init` makes a master key only when the
    copy has none (`/usr/bin/pacman-key:255-256`). No container, bind or
    environment variable is added.

  The two variables are set together, and only with `AURCACHE_PACMAN_CONF`.
  Otherwise the script refuses, as it refuses one of the two configurations
  without the other (`:284-285`). The worker relies on the script doing
  this, so `INTERFACE` becomes `"4"` in both places.

The import runs inside the container rather than as
`pacman-key --gpgdir "$copydir/..."` from the host, so that host root runs no
gpg against the copy beyond what `arch-nspawn` already does.

**The chroot worker's later containers.** Each later container up to and
including the dependency install starts through `arch-nspawn`, which imports
the host's keyring into the copy's again. That import adds keys, local
signatures and ownertrust, and removes none
(`/usr/bin/arch-nspawn:106-108`). So the local signature that the sync made
in the copy stays, and the key stays valid.
`test-sandbox.sh` proves it: its install from the signed database runs after
those imports ([section 5](#5-tests)).

**The offline install.** Under `PackageNever`, the dependency install checks
no package signature. It still checks the database's: pacman validates a sync
database each time that it registers one (`lib/libalpm/be_sync.c:758`), so
every pacman run in the copy runs gpg, the one under `aurcache-sandbox
offline` included. Verifying a signature needs only the keyring's files, and
no gpg-agent, so the sandbox's ban on connecting to a socket does not stop
it. `test-sandbox.sh` proves it: the install under the sandbox must succeed
against the signed database ([section 5](#5-tests)).

The key becomes valid in that keyring for every repository, not only the
instance's. That gives the server nothing that it does not have already: the
server writes the build's whole `pacman.conf` (`JobDescriptor::pacman_conf`),
so it already decides where every package of the build comes from. And the
server's default configuration verifies no official repository at all
(`aurcache-utils/src/job_config.rs:73-81`; see [Out of scope](#out-of-scope)).

### 3. SigLevel, and when a job carries the key

When the job carries `repo_key`, the worker sets the instance section to:

```
SigLevel = PackageNever DatabaseRequired TrustedOnly
```

Otherwise it keeps the template's, `Never`. The trust level is written out
because pacman fills the bits that a section leaves unset from `[options]`
(`src/pacman/conf.c:561-563`, applied to each repository at `:1420`). An
operator's `pacman_conf` with `TrustAll` there would otherwise weaken it.

The value is a constant, `VERIFIED_SIGLEVEL`, in `aurcache-worker-core::repo`.
A method there, `RepoSection::verified(&self) -> RepoSection`, returns a new
section with that value in its `SigLevel` line. `RepoSection` is built once,
when the client is, and has no method that changes it
(`aurcache-worker-core/src/repo.rs:61-137`), so the section that the client
keeps stays as rendered. `spec::for_job` and `devtools::write_configs` call
it for a job that carries the key. Only workers use it, so it is not shared
through `aurcache_common::repo`. The CLI's `SIGNED_SIGLEVEL`
(`aurcache-cli/src/repo.rs:29`) is what a client sets once the backfill is
complete, which is another rule. The upgrade's configuration does not list
the repository, so it does not change.

**Why the database's signature is enough.**

- `pacman -Sy` validates each database that it downloads
  (`lib/libalpm/be_sync.c:248`).
- pacman checks each package against the `%SHA256SUM%` that the database
  lists for it, whenever it does not check a signature
  (`lib/libalpm/be_package.c:317-329`). `pacman -Sw` runs that check too
  (`lib/libalpm/sync.c:1275`).
- With `PackageNever`, pacman downloads no package `.sig`
  (`lib/libalpm/sync.c:853`), and it does not fetch a cached package again
  for lack of one (`sync.c:751`).

So a package is authentic when the database is, whatever key signed the
package, or none. An entry without `%SHA256SUM%` is the exception: nothing
checks its package, under this `SigLevel` as under `Never`
([section 4](#4-failures)).

**When a job carries the key: whenever the server signs.** `Repository::init`
signs the databases too. After it has created what is missing and linked the
signatures, it finds with `databases_signed` each platform whose databases
the current key has not signed. It then commits one update that rewrites
them (`rewrite_databases`), and none when there are none. An update needs
the database connection, so `init` becomes
`async fn init(&self, db: &DatabaseConnection)`. The key is in place before
`init` runs (`main.rs:138-141`, `:147`), and the listeners start after it
(`:211-218`). A repository that does not sign has nothing to rewrite, so
`init` does for it what it does today. Tests that need a signing repository
over unsigned databases leave out its `init`.

After `init`, `trusted_key` is the loaded key, with no flag. That holds for
the life of the process:

- The key does not change while the server runs, and a restore that brings
  another key takes effect at the next start ([The server](#the-server)).
- Every update signs the databases that it writes, so no update can leave
  them unsigned.
- `recover` runs before `init`, so a plan that a restart interrupted, staged
  under another key or none, is in place before the check. `init` creates a
  platform's databases before it checks them, so a platform that this start
  created is signed too.

The invariant lives in `Repository`, and not in the order of the calls in
`main.rs`. The backfill's database step (`signing.rs:160-164`) would find
every platform signed, and write nothing. So it goes, and its test
(`a_backfill_signs_databases_nothing_else_would`) becomes a test of `init`.
A database left apart from its signature while the server runs is the
plan's to finish, as any update's is ([section 4](#4-failures)).

A failure of the rewrite fails `init`, which stops the server, as a key that
does not load does:

- Leaving `repo_key` out would need state that something sets later, which is
  what this design does without.
- Sending the key over databases that are not signed would fail every build
  at sync.
- The cost is that of a key that does not load: the server cannot show what
  is wrong, so its log must say it. A restart tries again.

This can stop a server that starts today:

- **A plan that stopped between a database's rename and its signature's.**
  The pair does not match, even under the same key. If `recover` cannot
  finish the plan, `init` begins an update, which tries to finish it first
  (`repository.rs:787-797`), fails again, and stops the server. Today such a
  plan fails every publication, but the server runs and serves.
- **A database that cannot be read, or is corrupt, on one platform.** Reading
  it fails, or its signature does not match it, so `init` tries to rewrite
  it, and that fails. This too can happen under the same key. Today it fails
  only that platform's publications.
- **No space left on the device** at the first start with signing on, or
  after a key change, when `init` rewrites every platform's databases. Today
  the backfill fails, and runs again later.

Any other pending update that `recover` could not finish stays non-fatal, as
today: with the databases signed, `init` begins no update. The operator docs
say that a signing server rewrites its unsigned databases at start, and
refuses to start if it cannot ([section 6](#6-pull-requests)).

| Server state | `backfilling` | Job | Worker |
|---|---|---|---|
| does not sign | (null) | no key | `Never` |
| signs, packages still being signed | true | key | the database's signature required |
| signs, backfill complete | false | key | the database's signature required |

What follows:

- Workers are protected from the first job, during the backfill too. Turning
  signing on, or replacing the key, costs one update at start. Any other
  start only reads the databases.
- During a key replacement, packages carry the old key's signatures or the
  new key's until the backfill ends. That does not matter to a worker, which
  checks no package signature.
- The chroot worker's shared cache needs no `.sig` beside its packages.

### 4. Failures

There is no path back to `Never`. The worker requires the database's
signature whenever the job carries a key, and the step that imports the key
is the one that runs pacman. If the import is skipped or fails,
`pacman -Sy` refuses the database for want of a trusted key, and the build
stops.

| Where | What fails | How the build ends |
|---|---|---|
| container | importing the key | `Interrupted`: "the build could not start: keyring failed: …" |
| container | the database's signature, at both tries of `pacman -Sy` | `Interrupted`: "… sync failed: …" |
| container | a dependency that is not the file that the database describes | `Failed`: "the build's dependencies could not be installed: …" |
| container, with an agent that predates `repo_key` | the key is never imported, so `pacman -Sy` refuses the database | `Interrupted`: "… sync failed: …", and `Failed` after `MAX_ATTEMPTS` |
| chroot | importing the key, or the database's signature at both tries of the sync | `Failed`: "Could not sync the package databases." |
| chroot | a dependency that is not the file that the database describes | `Failed`: "Could not download the build's dependencies." |
| chroot, with a script of interface 3 | | the worker refuses to start |

pacman's own words ("invalid or corrupted database (PGP signature)",
"invalid or corrupted package (checksum)", "key … is unknown") are in the
build log in every case. Nothing new is needed to carry them.

Known limitations:

- **The window between a database and its signature.** pacman downloads a
  database and then its `.sig`, in two requests. Those requests can straddle
  the two renames: both fall between them, or the database's download began
  before the first rename and the signature's request came after the second
  (`signed-repository.md`, "The window"). The sync then gets a database and a
  signature that do not match, and fails. Under `Never`, workers download no
  database signature (`be_sync.c:210`), so they never see it.
  - So both kinds of worker run `pacman -Sy` a second time when the first
    fails. pacman downloads a database that failed its check again
    (`be_sync.c:181`), so the second try gets a matching pair. A sync that
    fails for another reason, such as a mirror that is down, fails twice
    before the build does.
  - A chroot build would otherwise end `Failed`, and stay so until it is
    rebuilt. A container build would end `Interrupted` and be queued again,
    but that costs a container start and one of its `MAX_ATTEMPTS`
    (`worker_complete.rs:516-522`); the second try costs one `pacman -Sy`.
- **A database and its signature left apart.** A plan that fails between the
  two renames while the server runs leaves `repo.db` and its signature
  mismatched until the plan is finished: by the next update, which finishes
  it first, or by the publication that retries it
  (`aurcache-utils/src/publish.rs:50-60`). Until then every worker's sync
  fails at both tries. Container builds end `Interrupted` and are queued
  again, up to `MAX_ATTEMPTS`; chroot builds end `Failed`.
- **A restart under a build.** A build claimed before a restart that
  replaces or drops the key, and that syncs after the server has rewritten
  the database's signature, fails the same way.
- **Replay.** pacman checks that a database carries a trusted signature, not
  that it is the latest one. Someone on the path can serve an older genuine
  `repo.db` with its `.sig`, and the packages that it lists. A build then
  installs an older version of a dependency, possibly one that was retired
  on purpose. Over plain HTTP, nothing here stops that; an `https`
  repository URL does ([Alternatives](#alternatives), "Authenticating the
  transport").
- **A tampered dependency is `Failed`**, on every worker, so the build is not
  retried. The agent cannot tell a checksum refusal from a missing package
  without reading pacman's output, and the chroot worker cannot tell it from
  any other failure of the script.
- **An entry without `%SHA256SUM%` is not verified.** pacman installs its
  package unchecked, as under `Never` today, until the package is rebuilt.
  Only a database that something else wrote can leave one
  ([The server](#the-server)), and the backfill reports it as `NoChecksum` at
  every run.

### 5. Tests

Regressions go into the existing suites.

- `aurcache-common/tests/worker_protocol.rs`: a fixture of its own,
  `fixtures/worker-protocol/1/job_descriptor_repo_key.json`, and a test that
  a job without the field reads as `None`, the way `ssh_key` was added
  (`worker_protocol.rs:255`, `:338-350`). The existing fixtures do not
  change.
- `aurcache-utils`: `Repository::trusted_key` is `None` for a repository
  that does not sign, and the key for one that does. `init` signs unsigned
  databases and another key's. It writes nothing when they are signed, even
  with a pending update that cannot be finished, and nothing for a
  repository that does not sign (`repository.rs` tests). `descriptor` copies
  the key into the job (`job_descriptor.rs` tests).
- `aurcache-worker-core::repo`: `RepoSection::verified` writes
  `VERIFIED_SIGLEVEL` into the `SigLevel` line, adds one when the section has
  none, and leaves the `Server` line and the section name alone.
- `aurcache-worker-container::spec`: a job with a key gives a spec with the
  key and a verified section; a job without one gives `Never`, as today.
- `aurcache-build-agent/tests/interface.rs`: a fixture of its own for a spec
  with `repo_key`, beside `fixtures/interface-1/spec.json`, which does not
  change.
- `aurcache-worker`: `INTERFACE` is `"4"` in both places (`build.rs:227`
  already checks that they agree), `DEVTOOLS_ENV` carries the two new
  variables, and `devtools::write_configs` writes the key file and a
  verified section for a job with a key.
- `scripts/test-build-agent.sh`: the repository that stands for AURCache's
  (`thief`, leg 2) has its database signed with a throwaway P-384 key, and
  leg 2 gets `repo_key` and a verified section, so it proves that a
  dependency from a signed database installs. Leg 4, the arm64 container
  with the x86_64 agent (`test-build-agent.sh:28-29`), gets that repository
  and `repo_key` too, so the import and the verified sync run under
  emulation. Two new legs stop before makepkg, so they are cheap. One serves
  a dependency whose bytes are not the ones that the database describes, and
  must end in `Setup { Dependencies }`. One serves an unsigned `repo.db`, and
  must end in `Setup { Sync }` after both tries.
- `scripts/test-sandbox.sh`: its local repository (`file:///srv/aurcache`,
  `test-sandbox.sh:172`) has its database signed the same way, and the
  patched script is run with `AURCACHE_REPO_KEY`. It must install a
  dependency from it. That proves two things: the local signature survives
  the `arch-nspawn` calls after the sync, and the install under
  `aurcache-sandbox offline` verifies the database. It must also refuse a
  dependency whose bytes are not the ones that the database describes, and
  refuse `AURCACHE_REPO_KEY` without `AURCACHE_PACMAN_CONF`, or with a
  fingerprint that is not 40 uppercase hex digits. This is the suite for
  changes to the patched script. `test-kernel.sh` covers the pool and
  cgroups, which this does not touch.

How the test databases are signed is the implementer's choice: `gpg` and
`repo-add --sign` in the container, or the fixture behind
`scripts/test-signed-repo.sh` (`aurcache-utils/tests/signed_repository.rs`),
which signs with the server's own code.

**End to end.** The two nightly suites split: the kind suite runs with a
signing server, and `test-e2e.sh` stays unsigned, so the default
configuration keeps a nightly run from end to end.

- PR 1 needs none: workers ignore the field. `test-frontend.sh` already
  starts its server with `AURCACHE_SIGN=true` (`scripts/test-frontend.sh:122`)
  on every push, so `init` rewrites new, unsigned databases there.
- PR 2: the kind suite, with its server signing (`AURCACHE_SIGN` in
  `tests/e2e/topologies/kube/server.yaml`). Its `build` leg and its
  `repository` leg, where `kube-e2e-app` builds against `kube-e2e-dep` from
  the instance repository (`tests/e2e/topologies/kube/run.sh:642-650`), then
  run with the key. That is a dependency chain through the agent and
  `spec::for_job`, which the Docker worker shares. The PR runs it through the
  `run-e2e-kube` label. `test-e2e-hybrid.sh`, which AGENTS.md asks for on
  changes to the agent, runs once by hand, unchanged: its server does not
  sign, so it checks that a job without a key builds as before.
- PR 3: `test-e2e.sh` gains `E2E_SIGN=1`, which sets `AURCACHE_SIGN` on its
  server (`compose/docker-compose.e2e.yaml`). Its chroot worker then requires
  the signed database at sync. Its client install trusts the key and
  requires signatures (`validate`, `scripts/test-e2e.sh:180-206`, which uses
  `Optional TrustAll` today). That is the "Signing in `test-e2e.sh`" item of
  `signed-repository.md`. The PR runs it once by hand with `E2E_SIGN=1`; the
  nightly run leaves it unset.

The gap that remains is the chroot worker's. No nightly run puts it under a
signing server, and no suite runs it through a dependency chain against a
database that a running server signed: `hello` has no dependency from the
instance repository. The chain against a signed database is
`test-sandbox.sh`'s, on every push. `aurcache-worker`'s unit tests cover
what the worker hands the script.

### 6. Pull requests

Each one builds and passes its tests alone.

1. **The field and the server.** `TrustedKey` and `JobDescriptor::repo_key`
   in `aurcache-common`, with the fixture; the rewrite in `Repository::init`,
   and the backfill's database step gone; `Repository::trusted_key`;
   `descriptor` and `claim_job`. Docs:
   - in `docs/docs/workers/protocol.md`, a `repo_key` bullet among the job's
     fields (`:127-160`). It says what a worker does with the key, for
     people who write workers elsewhere: import it into a keyring that
     belongs to the build alone, sign it locally, and require the database's
     signature with `PackageNever DatabaseRequired TrustedOnly`;
   - in `docs/docs/Configuration/pacman-repo.md`, under "Turning it on", that
     a signing server rewrites its unsigned databases at start, and refuses
     to start if it cannot;
   - in `design/in-progress/signed-repository.md`, the "Startup order"
     paragraph (`:365-368`): `init` signs the databases too.

   Workers ignore the field, so nothing changes for builds yet.
2. **The container workers.** `VERIFIED_SIGLEVEL` and
   `RepoSection::verified`, `BuildSpec::repo_key` and its fixture,
   `spec::for_job`, the agent's import and second sync in the root step, the
   `test-build-agent.sh` legs, and the kind suite's signing server. Docs:
   - in `docs/docs/workers/docker.md` and `docs/docs/workers/kubernetes.md`, a
     short note: on a signing server, an agent override (`WORKER_BUILD_AGENT`,
     `WORKER_KUBE_AGENT_IMAGE`) that is older than the worker fails every
     build at sync;
   - in `docs/docs/Configuration/pacman-repo.md`, under "Limits", the bullet
     that says workers check no signatures (`:315-316`) says that Docker,
     Kubernetes and hybrid workers require the databases' signature, and
     that the chroot worker does not yet. The bullet about the window
     (`:311-314`) says that a worker's sync can meet it too, and tries again
     once.

   The Docker, Kubernetes and hybrid workers all verify from here.
3. **The chroot worker.** The patch change and `INTERFACE = "4"`, the key
   file and the two variables, the `test-sandbox.sh` checks, and
   `test-e2e.sh`'s `E2E_SIGN`. It uses the helper from 2, so it goes
   after it. Docs: the workers bullet in `pacman-repo.md` says what every
   worker checks, and that a package whose entry has no `%SHA256SUM%` is not
   checked. The "Workers hold no key" sentence (`:124-125`) is about signing
   keys, and stays.

---

## Out of scope

- **The official repositories.** The server's base configuration sets
  `SigLevel = Never` in `[options]` (`job_config.rs:75`), so packages from
  `core`, `extra` and `multilib` are not verified in any build either, nor is
  the image's or the chroot's upgrade. That is a wider gap than this one, with
  concerns of its own (the keyring in each builder image, Arch Linux ARM's
  keys, emulated builds). It deserves its own doc.
- **Per-worker keys, a keyring package, a rotation command**: see
  `signed-repository.md`, "What is left".
- **The chroot worker's own fetch of `repo.db`** for the cache reconcile
  (`repo_db.rs`). It is not verified, but it only decides what the cache
  keeps. pacman checks every package that it installs against the signed
  database, from a cache or not.
- **`build-once`**, which has no instance repository.
- **Clients during the backfill.** The same `SigLevel` would protect clients
  while the backfill runs; `aurcli repo config` gives them
  `Optional TrustAll` until it ends (`aurcache-cli/src/repo.rs:26`, `:161`).
  That is a change of its own.
- **The worker's TLS roots.** The worker's clients add the pinned CA with
  reqwest's `add_root_certificate` (`client.rs:268`, `:310`). In reqwest
  0.13.5 that adds the CA to the platform's roots rather than replacing them
  (`src/async_impl/client.rs:750-784`; `tls_certs_only` is the call that
  uses only the given roots, `:1902-1906`). So a server certificate from any
  publicly trusted CA, for the name that the worker dials, passes too.
  Someone who holds one can pose as the server to a worker. They cannot pass
  the worker's requests on to the real server, which checks the worker's
  client certificate in the handshake ([The gap](#the-gap)). So a forged
  `repo_key` comes only with a forged job, whose output goes to them and not
  into the instance repository. This design does not depend on fixing it.
  The fix applies to the whole job protocol.
- **Telling the server which workers verify**: see the open questions.

---

## Alternatives

**Authenticating the transport.** The server would serve the repository on
the worker listener too, over the TLS that the job protocol uses; a route is
allowed within protocol 1. The worker would point the build's `Server` line
at it, and add its pinned CA to the build's trust store. An `https`
`AURCACHE_PUBLIC_URL` with a public certificate is a variant of this that
AURCache does not have to build ([The gap](#the-gap)).

What it gains:

- It protects instances that do not sign. `AURCACHE_SIGN` is opt-in, and
  this design leaves those instances as they are.
- It stops replay ([section 4](#4-failures)): the build talks to the server
  itself.
- It has no window between a database and its signature, and no database
  left apart from its signature, since no build checks one.
- It needs no rewrite at start, so none of the ways in which that rewrite can
  stop a server ([section 3](#3-siglevel-and-when-a-job-carries-the-key)).

What it costs:

- Every build has to reach the worker listener, and builds are kept off it on
  purpose: `POST /worker/register` answers without a client certificate
  (`aurcache-api/src/worker.rs:277`, `init.rs:47-49`), so a build could file
  a registration. The Kubernetes worker's NetworkPolicy lets a build reach
  the repository, and "never the worker port"
  (`kubernetes/kube-worker/networkpolicy.yaml:40-52`). It works by port, so
  it cannot open that port to pacman and not to makepkg. The chroot worker's
  firewall accepts the `host:port` of each `Server` line of the build's
  `pacman.conf` before it refuses the server's hosts, and it matches every
  container of the build by its cgroup
  (`aurcache-worker/src/build_firewall.rs:12-21`, `:30-35`). So a `Server`
  line on the worker listener opens it to the whole build. Only the Docker
  worker loses nothing: by default, its builds reach that port already
  (`docs/docs/workers/docker.md:144-150`). A TLS listener of its own for the
  repository would avoid this, at the cost of another port, its certificate's
  names, and a rule for it in each policy.
- The CA goes into the trust store of each build, as root, before the sync.
  makepkg's downloads then trust it too. That gives the server nothing that
  it does not have already, since it writes the build's `pacman.conf`.
- The worker rewrites the `Server` line. A worker can reach the repository at
  another address than the server's, which is what `AURCACHE_REPO_HOST` and
  `AURCACHE_REPO_URL` are for (`aurcache-worker-core/src/repo.rs:70-81`);
  the build would need to reach the worker listener's address instead, with
  a name that its certificate lists (`AURCACHE_TLS_SANS`).
- The server serves package traffic on the worker listener, through its own
  TLS. In the Kubernetes deployment, nginx serves the repository today.

Where an `https` public URL is available, it is the better protection, and
it needs nothing from this doc. Built into AURCache, it would open the worker
protocol to builds on two of the three kinds of worker, or need a third
listener. Signing protects against a forged dependency without either, on
every instance that signs. Not adopted; a TLS listener for the repository,
for instances that do not sign, would be a design of its own.

**`Required`, once the backfill is complete.** Workers would use
`PackageRequired DatabaseRequired`, as clients do once the backfill ends
(`aurcache-cli/src/repo.rs:161`), and a job would carry the key only after a
backfill run found nothing left to sign. That checks each package's own
signature as well. But workers would be unprotected for the whole backfill:
after turning signing on, or after a key replacement, for as long as signing
every package takes. That can have no end: an entry without `%SHA256SUM%`,
or a file that cannot be read as a package, keeps the backfill incomplete
until its package is rebuilt (`signing.rs:104-108`). It would also need each
package's `.sig` in the chroot worker's shared cache, or pacman downloads the
package again (`sync.c:746-761`). And a package's signature tells a build
nothing that the checksum in a signed database does not.

**A gate that the backfill opens.** The backfill could rewrite the databases
first and then set a flag, and `trusted_key` would read it. That is state,
and jobs claimed before the first run get no key. The rewrite at start gives
the same guarantee before any job is claimed, without state. The gate could
also wait for every entry to carry a checksum. That protects nothing: with
the gate shut, every build uses `Never`, and with it open, such an entry
installs unchecked either way (`be_package.c:317-329`).

**Leaving `repo_key` out when the rewrite at start fails.** The server would
start, and builds would use `Never`. That needs the flag that the design
avoids, and something to set it once a later update has signed the
databases. Stopping the server is simpler, and such a failure fails every
publication too ([section 3](#3-siglevel-and-when-a-job-carries-the-key)).

**The key in `RegisterStatus`.** Every restart makes every worker register
again, and the key does not change while the server runs, so the key would
arrive in time and stay right. But the client would have to keep it in
mutable state, replaced on each `register`, since its `[repo]` section is
fixed today (`client.rs:290-330`), and hand it to each build. In the job, it
comes with the rest of what a build needs from the server, once per build.

**A route behind worker mTLS** (`GET /worker/repo/key`). A route is allowed
within protocol 1. But the worker would fetch it for each job, to stay
current, which is the job field with one more request; or cache it, which
brings back the question of when to fetch it again.

**A fingerprint in the job, the key from `GET /api/repo/key`.** The worker
knows the worker listener's address, not the API's (`AURCACHE_URL` names
the former). It would need a second address, and a failure mode of its own,
for a key that fits in the job.

**The worker host's keyring** (chroot worker). `arch-nspawn` imports the
host's keyring into every copy, so trusting the key there would reach every
build. But on a native install that keyring is the operator's own system
keyring, and the worker would make the operator's pacman trust the instance
key. It would also outlive a key change: a replaced key would stay trusted
until someone removed it.

**The base chroot's keyring** (chroot worker). Imported once per key, it
would save the import in each build. But the base is shared by concurrent
builds, and each refresh starts from a snapshot of it, so a replaced key
would stay trusted there too.

**`TrustAll`, with the key added but not signed.** This keeps the key's
trust out of the other repositories. But `TrustAll` accepts any key in the
keyring for the instance repository: every Arch packager's key, and on the
chroot worker whatever the host's keyring holds. That widens what the
instance repository accepts, to narrow a trust that gives the server nothing
new (see [section 2](#2-where-the-key-is-trusted)).

**`DatabaseOptional`.** An attacker who controls the path removes the
database's signature, and `Optional` accepts that. It protects nothing.

**A `SigLevel` value in the job, beside the key.** Two fields that can
disagree: a required signature without a key, or a key with `Never`. The
key's presence says everything that the worker needs.

**The next agent interface.** The worker could write interface 2 into a spec
that carries `repo_key`, and 1 into any other. An older agent would then
refuse it with a clear message, and only on a signing server. But the agent
refuses every interface other than its own
(`aurcache-build-agent/src/agent/build/mod.rs:188-193`), and the Kubernetes
worker refuses a pod whose agent speaks another interface
(`aurcache-worker-kube/src/transfer.rs:260-263`). Both would have to accept
two interfaces, with fixtures for each. That serves one case: an agent
override that is older than the worker. That case already fails closed, at
sync; the server stops queueing the build again after `MAX_ATTEMPTS`; and
the worker docs name the cause ([section 6](#6-pull-requests)). Not adopted.

**The next worker protocol.** Not needed: the field is optional, and its
absence means what it means today.

---

## Open questions

- **Should a signing server refuse jobs to a worker that does not verify?**
  An old worker ignores `repo_key`, and the server cannot tell. A
  declaration in `RegisterRequest` (an optional field) would let the server
  show it on the Workers page, or refuse such a worker. Not proposed here.
- **Should a checksum refusal be `Interrupted`?** Under this design, a
  tampered dependency ends `Failed` on every worker. Telling it apart from a
  missing package means reading pacman's output. Not proposed.
