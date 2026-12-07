# Workers verifying the repository's signatures

Status: **Proposed** · Last updated: 2026-12-07

Upstream issue: Lukas-Heiligenbrunner/AURCache#274 ("Feature: Signed packages &
repo"). Signing itself is in `design/in-progress/signed-repository.md`. This
doc covers the part of it that concerns workers.

A build installs its dependencies from the instance's own repository, and
every worker does that with `SigLevel = Never`. This doc makes workers require
the instance's signatures there, once the server has signed everything that
the repository lists.

Code is cited from upstream/master at `47e5e1c9`.

---

## The gap

- The server renders the `[repo]` section for workers with
  `SigLevel = Never` (`backend/aurcache-api/src/worker.rs:94-101`) and sends
  it with every registration (`worker.rs:352`). Each worker appends it to the
  `pacman.conf` of every build (`backend/aurcache-worker-core/src/repo.rs:244`).
- The section points where `AURCACHE_PUBLIC_URL` says, which is plain HTTP
  unless the operator says otherwise (`worker.rs:77-87`).
- The job protocol runs over TLS, against the CA that the worker pinned, with
  the worker's client certificate (`aurcache-worker-core/src/client.rs:290-330`).

So someone on the path between a worker and the repository can serve another
`repo.db` and another dependency. The build installs that dependency as root
before makepkg runs, and the server then signs whatever the build produced.
Signing protects clients from that attacker, but not the builds.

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
  chroot, syncs every database with `pacman -Sy`, upgrades without the
  instance repository, and then downloads and installs the dependencies with
  `pacman -Sw` and `pacman -S` (`packaging/patch-makechrootpkg.py:239-315`
  and `:316-399`). `stage_build_deps` (`job.rs:740`) only decides which
  dependencies those are, from the `.SRCINFO`. It never runs pacman.
- Every container before the dependency install starts through devtools'
  `arch-nspawn`. At every call, that imports the host's pacman keyring into
  the copy's keyring: the public keys with their local signatures, and the
  ownertrust (devtools 1.5.3, `/usr/bin/arch-nspawn:106-108`). The import adds
  keys and removes none.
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
  cache (`repo_db.rs`, `cache.rs:595`, `cache.rs:684`). That cache never holds
  a `.sig`: `is_package_artifact` leaves signatures out of what is promoted
  into it (`cache.rs:1003-1005`).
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
- The agent's root step writes that `pacman.conf`, runs `pacman-key --init`,
  then `pacman -Sy` and `pacman -Su` without the instance repository
  (`aurcache-build-agent/src/agent/build/mod.rs:228-232`, `:325-346`). It
  installs the dependencies as root later, once the build user has printed
  the `.SRCINFO` (`mod.rs:267`).
- The container is made for one build.
- A root step that fails ends as `Ended::Setup { step, message }`
  (`aurcache-build-agent/src/report.rs:62-83`). The worker reports
  `SetupStep::Dependencies` as `Failed`, and every other step as
  `Interrupted`, with the step and the message as the reason
  (`aurcache-worker-container/src/outcome.rs:67-107`).
- The agent can be another build than the worker: `WORKER_BUILD_AGENT`, and
  the image that `WORKER_KUBE_AGENT_IMAGE` names
  (`aurcache-worker-kube/src/config.rs:128`). Within interface 1, `BuildSpec`
  only gains optional fields (`aurcache-build-agent/src/spec.rs:1-12`).

### The server

- The key is loaded at start (`aurcache/src/main.rs:139`), so the key, and
  whether the repository signs at all, never change while the server runs.
  A key change is always a restart.
- `Repository` holds a flag, `complete`, which is false when it is built
  (`aurcache-utils/src/repository.rs:74-81`, `:524-530`). The backfill job
  sets it once a run finds nothing left to sign
  (`aurcache-scheduler/src/signing_backfill.rs:44`,
  `repository.rs:559-563`). Nothing sets it back. `GET /repo/signing` reports
  `backfilling` as its negation (`repository.rs:549-555`).
- So `backfilling` is true after every start, until the first backfill run
  ends. After a key replacement it stays true until every entry carries the
  new key's signature, because another key's signature counts as none.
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
/// The key that signs everything in the instance repository, when a build
/// must require those signatures. Absent when the repository is not signed,
/// or not yet all signed with this key.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub repo_key: Option<RepoKey>,

pub struct RepoKey {
    /// 40 uppercase hex digits, as `pacman-key --lsign-key` takes it.
    pub fingerprint: String,
    /// The public key, armored, as `GET /api/repo/key` serves it.
    pub armored: String,
}
```

On the server, `claim_job` (`worker.rs:405`) asks a new
`Repository::signed_with() -> Option<RepoKey>`: the key while the repository
signs and `complete` is true, `None` otherwise.
`job_descriptor::descriptor` (`aurcache-utils/src/job_descriptor.rs:14`)
takes the answer as an argument and copies it into the job.

**Per job.** The answer changes while the server runs, when the backfill
completes. A job is always claimed after the registration that the server
last asked for, so a job carries the current answer, and the worker keeps no
state for it. A claim happens once per build; an idle poll is a `204` with no
body (`worker.rs:389`).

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
| new | new, backfilling | No `repo_key`: `Never`. |
| new | new, signing and complete | `Required`, with the key trusted. |

### 2. Where the key is trusted

pacman has one keyring per configuration (`GPGDir`, in `[options]`), not one
per repository. So the key cannot be trusted for the instance repository
alone. It is added and locally signed in a keyring that belongs to one build
and is thrown away with it:

- **Container workers.** `BuildSpec` gains `repo_key: Option<RepoKey>`,
  optional, so interface 1 stays. `spec::for_job` copies it from the job. In
  the root step, right after `pacman-key --init` and before `pacman -Sy`, the
  agent writes the armored key to a file that only root can read, then runs
  `pacman-key --add <file>` and `pacman-key --lsign-key <fingerprint>`. A
  failure is `SetupStep::Keyring`.
- **The chroot worker.** The worker writes the armored key into the job's
  config directory, beside the two `pacman.conf` files. It passes its path as
  `AURCACHE_REPO_KEY` and the fingerprint as `AURCACHE_REPO_FINGERPRINT`;
  both go into `DEVTOOLS_ENV` and into the script's `check_root` list
  (`patch-makechrootpkg.py:231-237`). A new patch, just before the sync's
  `pacman -Sy` (`patch-makechrootpkg.py:302-307`), starts one container
  through `arch-nspawn` with the key file bound read-only, and runs
  `pacman-key --init`, `--add` and `--lsign-key` in it. `--init` makes a
  master key only when the copy has none (`/usr/bin/pacman-key:255-256`).
  On failure the script dies with "Could not trust the repository's key".
  The worker now relies on the script doing this, so `INTERFACE` becomes
  `"4"` in both places.

The import runs inside the container rather than as
`pacman-key --gpgdir "$copydir/..."` from the host, so that host root runs no
gpg against the copy beyond what `arch-nspawn` already does.

The key becomes valid in that keyring for every repository, not only the
instance's. That gives the server nothing that it does not have already: the
server writes the build's whole `pacman.conf` (`JobDescriptor::pacman_conf`),
so it already decides where every package of the build comes from. And the
server's default configuration verifies no official repository at all
(`aurcache-utils/src/job_config.rs:73-81`; see [Out of scope](#out-of-scope)).

### 3. SigLevel

The worker sets the instance section's `SigLevel` from the job: `Required`
when the job carries `repo_key`, else the template's, which is `Never`. A
helper in `aurcache-worker-core::repo` rewrites the section's `SigLevel`
line (`RepoSection::requiring_signatures`); `spec::for_job` and
`devtools::write_configs` call it. The upgrade's configuration does not list
the repository, so it does not change.

| Server state | `backfilling` | Job | Worker |
|---|---|---|---|
| does not sign | (null) | no key | `Never` |
| signs, first backfill after turning signing on | true | no key | `Never` |
| signs, after any restart, until the first run ends | true | no key | `Never` |
| signs, after a key replacement, old and new signatures mixed | true | no key | `Never` |
| signs, a listed file that clients can install but the server cannot sign | true | no key | `Never` |
| signs, backfill complete | false | key | `Required` |

`Required` is `PackageRequired DatabaseRequired` with the default
`TrustedOnly`: pacman checks the database's signature at `pacman -Sy` and
each package's at install. It checks a package against the signature in its
`%PGPSIG%` entry when there is one (pacman `lib/libalpm/be_package.c:303-345`,
git `a6f7467d`). This is the rule that `aurcli repo config` gives clients
(`aurcache-cli/src/repo.rs:161`), so a worker never requires what a client is
not yet told to require, and mixed keys never reach a worker that requires
signatures.

The cost is that a worker is not protected while the server backfills. After
a plain restart, that lasts until the first backfill run ends, which is one
read of each platform's `repo.db` when nothing is left to sign. After turning
signing on, or replacing the key, it lasts as long as the backfill.

**The chroot worker's package cache.** Under a `SigLevel` that requires
package signatures, pacman downloads a cached package again when no
`<file>.sig` is beside it in a cache directory (`lib/libalpm/sync.c:746-761`).
The shared cache never holds one (`cache.rs:1003-1005`), so every build would
download its instance-repository dependencies again. `promote_job_pkgs`
moves each package's `.sig` along with it. Eviction and the reconcile already
remove the `.sig` with its package (`cache.rs:785-786`, `:1078`).

### 4. Failures

There is no path back to `Never`. The worker writes `Required` whenever the
job carries a key, and the step that imports the key is the one that runs
pacman. If the import is skipped or fails, `pacman -Sy` refuses the
database for want of a trusted key, and the build stops.

| Where | What fails | How the build ends |
|---|---|---|
| container | importing the key | `Interrupted`: "the build could not start: keyring failed: …" |
| container | the database's signature, at `pacman -Sy` | `Interrupted`: "… sync failed: …" |
| container | a package's signature, at the dependency install | `Failed`: "the build's dependencies could not be installed: …" |
| container, with an agent that predates `repo_key` | the key is never imported, so `pacman -Sy` refuses the database | `Interrupted`: "… sync failed: …" |
| chroot | importing the key, the database's signature, or a package's | `Failed`, with the script's message and pacman's in the log |
| chroot, with a script of interface 3 | | the worker refuses to start |

pacman's own words ("invalid or corrupted package (PGP signature)", "key …
is unknown") are in the build log in every case. Nothing new is needed to
carry them.

Known limitations:

- **The window between a database and its signature.** A `pacman -Sy` that
  falls between the two renames gets the new database and the old signature,
  and fails (`signed-repository.md`, "The window"). Under `Never`, workers
  never see it. A container build is retried, being `Interrupted`. A chroot
  build fails, as it does today when a mirror fails at sync.
- **A restart under a build.** A build claimed before a restart that
  replaces or drops the key, and that syncs after the server has rewritten
  the database's signature, fails the same way.
- **A tampered dependency is `Failed`**, on every worker, so the build is
  not retried. The agent cannot tell a signature refusal from a missing
  package without reading pacman's output, and the chroot worker cannot tell
  it from any other failure of the script.

### 5. Tests

Regressions go into the existing suites.

- `aurcache-common/tests/worker_protocol.rs`: a fixture of its own,
  `fixtures/worker-protocol/1/job_descriptor_repo_key.json`, and a test that
  a job without the field reads as `None`, the way `ssh_key` was added
  (`worker_protocol.rs:255`, `:338-350`). The existing fixtures do not
  change.
- `aurcache-utils`: `Repository::signed_with` is `None` for a repository that
  does not sign, `None` before `mark_signed` and the key after it
  (`repository.rs` tests); `descriptor` copies it into the job
  (`job_descriptor.rs` tests).
- `aurcache-worker-core::repo`: `requiring_signatures` rewrites the
  `SigLevel` line, adds one when the section has none, and leaves the
  `Server` line and the section name alone.
- `aurcache-worker-container::spec`: a job with a key gives a spec with the
  key and a `Required` section; a job without one gives `Never`, as today.
- `aurcache-build-agent/tests/interface.rs`: a fixture of its own for a spec
  with `repo_key`, beside `fixtures/interface-1/spec.json`, which does not
  change.
- `aurcache-worker`: `INTERFACE` is `"4"` in both places (`build.rs:227`
  already checks that they agree); `DEVTOOLS_ENV` carries the two new
  variables; a promoted package brings its `.sig` into the shared cache.
- `scripts/test-build-agent.sh`: the repository that stands for AURCache's
  (`thief`, leg 2) is signed with a throwaway P-384 key, and leg 2 gets
  `repo_key` and a `Required` section, so it proves that a signed dependency
  installs. Two new legs stop before makepkg, so they are cheap: one serves a
  dependency whose bytes are not the ones signed, and must end in
  `Setup { Dependencies }`; one serves an unsigned `repo.db`, and must end in
  `Setup { Sync }`.
- `scripts/test-sandbox.sh`: its local repository (`file:///srv/aurcache`,
  `test-sandbox.sh:172`) is signed the same way, and the patched script is run
  with `AURCACHE_REPO_KEY`. It must install the signed dependency, and refuse
  one whose bytes are not the ones signed. This is the suite for changes to
  the patched script. `test-kernel.sh` covers the pool and cgroups, which
  this does not touch.

How the test repositories are signed is the implementer's choice: `gpg` and
`repo-add --sign --include-sigs` in the container, or the fixture behind
`scripts/test-signed-repo.sh` (`aurcache-utils/tests/signed_repository.rs`),
which signs with the server's own code.

### 6. Pull requests

Each one builds and passes its tests alone.

1. **The field and the server.** `RepoKey` and `JobDescriptor::repo_key` in
   `aurcache-common`, with the fixture; `Repository::signed_with`;
   `descriptor` and `claim_job`; the row for `repo_key` in
   `docs/docs/workers/protocol.md`. Workers ignore the field, so nothing
   changes for builds yet.
2. **The container workers.** `RepoSection::requiring_signatures`,
   `BuildSpec::repo_key` and its fixture, `spec::for_job`, the agent's import
   in the root step, and the `test-build-agent.sh` legs. The Docker,
   Kubernetes and hybrid workers all verify from here.
3. **The chroot worker.** The new patch and `INTERFACE = "4"`, the key file
   and the two variables, the `.sig` promotion, and the `test-sandbox.sh`
   check. It uses the helper from 2, so it goes after it.

Then the docs: the "Workers hold no key" paragraph and the "Limits" bullet
in `docs/docs/Configuration/pacman-repo.md:124` and `:315`, with the last PR.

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
  keeps; pacman checks every package that it installs, from a cache or not.
- **`build-once`**, which has no instance repository.
- **Telling the server which workers verify**: see the open questions.

---

## Alternatives

**The key in `RegisterStatus`.** Every restart makes every worker register
again, and a key change is always a restart, so the key would arrive in
time. But `backfilling` is true after every start until the first backfill
run ends, which is exactly when workers register again. A registration could
therefore carry only the key, and each job would still need a second signal
for "require it now". The client would also have to keep the key in mutable
state, replaced on each `register`, since its `[repo]` section is fixed today
(`client.rs:290-330`). That is two fields in two messages that can
disagree, to avoid sending the key with each job.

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
would save one container per build. But the base is shared by concurrent
builds, and each refresh starts from a snapshot of it, so a replaced key
would stay trusted there too.

**`SigLevel = Required TrustAll`, with the key added but not signed.** This
keeps the key's trust out of the other repositories. But `TrustAll` accepts
any key in the keyring for the instance repository: every Arch packager's
key, and on the chroot worker whatever the host's keyring holds. That widens
what the instance repository accepts, to narrow a trust that gives the server
nothing new (see [section 2](#2-where-the-key-is-trusted)).

**`DatabaseRequired PackageNever` while backfilling.** pacman checks a
package's `%SHA256SUM%` from the database whenever it does not check a
signature (`be_package.c:317-329`), so a signed database alone would
authenticate every package, whatever key signed each one. But the server
does not know when the databases carry the current key's signature: at the
first start with signing on, or with a new key, they carry none or the old
one until an update or the backfill writes them again. That would be a new
state to track, for protection during the backfill alone.

**`SigLevel = Optional` while backfilling.** An attacker who controls the
path removes the signatures, and `Optional` accepts that. And during a key
replacement, `Optional` refuses the old key's signatures, which pacman checks
whenever it finds them. It protects nothing and breaks builds.

**A `SigLevel` value in the job, beside the key.** Two fields that can
disagree: a `Required` without a key, or a key with `Never`. The key's
presence says everything that the worker needs.

**The next agent interface.** An agent of interface 1 would refuse every
spec of interface 2 with a clear message. But it would refuse it on every
instance, signed or not. With an optional field, an old agent fails only
where the server requires signatures, and fails closed, at sync.

**The next worker protocol.** Not needed: the field is optional, and its
absence means what it means today.

---

## Open questions

- **Should a signing server refuse jobs to a worker that does not verify?**
  An old worker ignores `repo_key`, and the server cannot tell. A
  declaration in `RegisterRequest` (an optional field) would let the server
  show it on the Workers page, or refuse such a worker. Not proposed here.
- **The worker's TLS trust.** The worker's clients add the pinned CA with
  reqwest's `add_root_certificate` (`client.rs:268`, `:310`). In reqwest
  0.13.5 that adds the CA to the platform's roots rather than replacing them
  (`src/async_impl/client.rs:750-784`; `tls_certs_only` is the call that
  uses only the given roots, `:1902-1906`). So a server certificate from
  any publicly trusted CA, for the name that the worker dials, passes too.
  The key in the job is only as authentic as that channel. That is a
  separate fix, and it applies to the whole job protocol, not only to this.
- **The chroot copy's keyring across `arch-nspawn` calls.** Read from
  devtools 1.5.3, the import at each call only adds keys and ownertrust, so
  the local signature made in the copy should survive the calls that follow.
  `test-sandbox.sh` has to confirm it; it was not run for this doc.
- **Should a signature refusal be `Interrupted`?** Under this design, a
  tampered dependency ends `Failed` on every worker. Telling it apart from a
  missing package means reading pacman's output. Not proposed.
