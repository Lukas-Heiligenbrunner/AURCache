---
sidebar_position: 4
---

# Upgrading

This page tells you what changes between releases, and what you can do about
it. The newest release comes first. To upgrade from 0.5, start at
[From 0.5](#from-0-5), which tells you what to read next.

An install keeps running when it pulls a new release, and needs no step on
this page for that. Some builds can fail until you make a change, though. See
[Builds that can fail](#builds-that-can-fail). When the software finds
something that you can improve, it logs a warning that names the fix. This
page lists those warnings, and the recommendations that no warning covers.

## From 0.6 {#from-0-6}

### Upgrade steps {#upgrade-steps}

Upgrade the server first (recommended). A 0.7 worker also works with a 0.6
server, and the reverse, because both speak worker protocol 1. Thus the order
does no harm if you cannot choose it. But a 0.7 chroot worker keeps the
builds of AUR packages off your local network only with a 0.7 server. With an
older server, these builds can reach your local network, as on 0.6.0. The
worker then warns once, and tells you to upgrade the server.

1. Optional: make a backup of your own (see [Backing up](#backing-up)). It
   also keeps the repository, which [the server's copy](#server-copy) does
   not.
2. If a compose file names a version tag, such as `:v0.6.0` or `:v0.5.0`,
   change it to `:0.7.0`. A setup on `:latest` gets 0.7.0 at its next pull.
   0.5 published its ARM64 images under tags with `-aarch64`, such as
   `:latest-aarch64` or `:v0.5.0-aarch64`. The images are now multi-arch.
   Thus change such a tag to `:0.7.0` or `:latest` too.
3. Pull the new images, or upgrade the packages. Then run the new release:
   - Compose: if the compose file runs `postgres:latest`,
     [pin PostgreSQL](#pin-postgresql) first (recommended). Then run
     `docker compose pull`. Then run `docker compose up -d`. If you start
     some services with a profile, such as `--profile arm`, give it to both
     commands.
   - TrueNAS custom app: if the app runs `postgres:latest`,
     [pin PostgreSQL](#pin-postgresql) first (recommended). TrueNAS does not
     pull a tag again that it already has. Change the tag in the app's
     configuration, or run `midclt call -j app.pull_images <app>` in the
     TrueNAS shell. That command pulls all the app's images and deploys the
     app again.
   - Native packages: upgrade them with `sudo pacman -Syu`, or with your AUR
     helper, such as `paru -Syu`. When `pacman.conf` on this machine lists
     the repository of this instance, pacman cannot sync while the server is
     stopped, as after a backup of your own. In that case, upgrade with
     `sudo pacman -Su` or `paru -Su`, which do not sync. They use the
     databases that `sudo pacman -Syuw` synced before the backup. Then
     restart each service that you run, such as
     `sudo systemctl restart aurcache`.
4. Recommended: read the logs of the server and of each worker. The warnings
   that this page lists say how to fix their cause. The
   [recommendations](#recommended-0-6) below explain them.

### Builds that can fail {#builds-that-can-fail}

Builds can do less in 0.7 than in 0.6, and the server checks more. Until you
make a change, the builds below can fail.

#### A PKGBUILD that runs `sudo` {#sudo}

Build code cannot become root, on the chroot worker and on the Docker worker.
The build user has no `sudo`. Before the build, the worker installs the
build's dependencies as root. A PKGBUILD that runs `sudo` itself fails, and
needs a change. See
[What runs as root](../workers/split-chroot.md#what-runs-as-root).

#### A `check()` that needs setuid helpers {#setuid-checks}

A build runs with `no_new_privs`. Thus setuid helpers, such as `newuidmap`,
`newgidmap` or `fusermount3`, do not work in it. A package whose `check()`
needs one of them fails its checks. Build such a package with `--nocheck`.

#### A package that fetches from your local network {#local-network}

This applies to an AUR package, or a package from a public git host, on a
chroot worker. A new setting, `build_local_network`, decides which builds can
reach your local network. Its values are `auto`, `on` and `off`. With `auto`,
the default, the builds of a package from a git repository on your local
network can reach that network, and other builds cannot.

The package's page shows what `auto` decides for it. See
[Packages that may reach the local network](../workers/split-chroot.md#packages-that-may-reach-the-local-network).

When the policy refuses a build a local address, the build's log ends with:

```text
[worker] this package's builds may not reach the local network. A package that tries to may be probing your network. Only for a package that you trust, such as one from your own repository, set its build_local_network setting to on: …
```

For a package that you trust, set `build_local_network` to `on`. To open
one `host:port` to every build of a worker, such as a distcc helper, add it
to `WORKER_BUILD_ALLOW` instead.

#### One package per package name {#one-package-per-package-name}

Only one package at a time can build a package name. Another package can
already build one of the names of a package. The server then refuses to add
that package, or to refresh its source
(`'foo' is already built by package 'bar'`). A build that publishes a name
removes the entry of any other package for that name from the repository.
Such an entry can come from a package whose source no longer builds the name.
Earlier releases published both when their versions were different, so
`repo.db` could list a name twice.

At each start, the log names the packages whose sources build the same name
(`'x' is built by more than one package`). Their updates and builds fail until
only one of them builds it. This can happen after an upgrade from 0.5. For
example, one package builds a split package, and you also added that split
package as a package of its own. To keep the package that builds all the
names:

1. Find the packages that depend on the package that you remove.
   `aurcli pkg get <removed>` lists them under `dependents`. While another
   package depends on a package, the removal keeps it. Point each dependent
   package at the package that you keep, with
   `aurcli pkg dep replace <dependent> <removed> <kept>`. When the server
   refuses this, remove the dependent package too. Add it again after step 3.
2. Remove the other package, with `aurcli pkg rm <package>` or with **Remove
   package** on its page.
3. Update the package that you keep, with
   `aurcli pkg update --force <package>`. This records its names and its
   dependencies again, and builds it.

#### Native worker: a protected-path list larger than 1 MiB {#large-protected-list}

When `/etc/aurcache/sandbox-protected` is larger than 1 MiB and the build user
can read it, every build fails with `cannot read the protected-path list`.
0.6.0 built with such a list. List only the paths that a build must never
read. See
[the sandbox](../setup/native.md#aurcache-build-the-patched-makechrootpkg).

### Recommended {#recommended-0-6}

Builds continue without these steps. Find the group of each component that you
run. Each group starts with the steps that cost the least. Most steps show the
warning that the software logs. A step that no warning covers says so.

#### Server {#recommended-server}

1. **Give each port variable a port number.** When `AURCACHE_HTTP_PORT`,
   `AURCACHE_REPO_PORT` or `AURCACHE_WORKER_PORT` is not a port, the server
   listens on the default port and warns:

   ```text
   AURCACHE_REPO_PORT is `80a`, which is not a port, so the server uses the default port, 8081. To remove this warning, set AURCACHE_REPO_PORT to a port number from 1 to 65535.
   ```

   On Kubernetes, a Service named `aurcache-worker` sets
   `AURCACHE_WORKER_PORT` to a value such as `tcp://10.43.0.12:8083`. The
   warning then also tells you to set `enableServiceLinks: false` in the pod
   spec. See
   [Kubernetes service links](../Configuration/environment-variables.md#kubernetes-service-links).

2. **Set durations and sizes above zero.** A `0` for `JOB_TIMEOUT`,
   `VERSION_CHECK_INTERVAL` or `MAX_ARTIFACT_SIZE` gives the default. A
   stored `0`, such as one from 0.5 or from a restored database, also gives
   the default. The server then warns, for example:

   ```text
   JOB_TIMEOUT is "0": expected a duration above zero such as 1h. The server uses the built-in default, 1h. Set JOB_TIMEOUT to a valid value, or unset it.
   ```

   For a variable, remove it. You can also set a value above zero. For a
   stored value, the warning names the page that has it: the **Settings**
   page, or the **Build config** of a package. Change or reset the value
   there.

3. **Remove `/` from `AURCACHE_PROTECTED_DIR`.** An entry that is `/`, or a
   path that resolves to it, protects nothing. The server ignores it, and
   warns:

   ```text
   `/` in AURCACHE_PROTECTED_DIR protects nothing and is ignored. List the directories to protect. See …
   ```

   Name the directories to protect instead. See
   [More directories to protect](../Configuration/package-parsing.md#protected-directories).

4. **PostgreSQL: let the server copy the database.**
   [The server's copy](#server-copy) needs the `CREATEDB` privilege for
   `DB_USER`. When the copy fails, the upgrade continues, and the log says
   why:

   ```text
   Upgrading the database without a copy of it, as the copy failed: … To keep a copy at the next upgrade, give the role aurcache the CREATEDB privilege and stop every other session on the database before that upgrade, or dump the database with pg_dump before it.
   ```

   The user that the official `postgres` image creates (`POSTGRES_USER`) is
   a superuser, and has the privilege. For another role, run
   `ALTER ROLE aurcache CREATEDB;` as a superuser.

5. **When `DB_TYPE` is not `POSTGRESQL`, set it to `SQLITE` or unset it.**
   The server uses SQLite for such a value, as earlier releases did, and warns
   (`DB_TYPE is "postgres", which is not POSTGRESQL, so the server uses SQLite. …`).
   Do not set `POSTGRESQL` instead: that opens another database, which does
   not have your data.

6. **With OAuth, set `SECRET_KEY`.** Without it, users must sign in again
   after each restart. The server warns:

   ```text
   SECRET_KEY is not set. So the server makes a new key at each start, and users must sign in again after each restart. To keep sign-ins across restarts, set SECRET_KEY to 32 or more random characters. …
   ```

   0.7 accepts a `SECRET_KEY` of 32 to 63 bytes, which stopped the API in
   0.6.

7. **Configure authentication.** Without
   [authentication](../Configuration/authentication.md), the API asks for no
   token. A build that reaches the API can then add, change and remove
   packages, and change settings. No warning tells you.

   On the Docker worker, which the hybrid image runs, every build reaches the
   API (see
   [What builds can reach on the network](../workers/docker.md#what-builds-can-reach-on-the-network)).
   On a chroot worker with [`auto`](#local-network), the builds of a package
   from your own git server can reach it. Configure authentication wherever
   builds run code that you did not write.

#### Chroot worker {#recommended-chroot-worker}

This applies to the `aurcache-worker` image and to the native `aurcache-worker`
package.

1. **Remove `WORKER_BUILD_FIREWALL=0`.** This applies also to the values
   `false`, `no` and `off`. In 0.6.0, these values disabled only the
   `iptables` rule that kept builds off the worker port. In 0.7, the same
   values disable the whole build network policy. Builds can then reach the
   server's API and your local network. The worker warns at each start:

   ```text
   WORKER_BUILD_FIREWALL is off: builds can reach the server's API and worker protocol, and the worker's local network. To apply the build network policy, unset WORKER_BUILD_FIREWALL or set it to auto. See …
   ```

   Remove the variable. For builds that need your local network, see
   [A package that fetches from your local network](#local-network).

2. **Keep `WORKER_GIT_SSH_KEY` from builds.** A build that can read the key
   file can copy the key. The worker warns at startup:

   ```text
   A build can read the default SSH key's file itself, not only use the key through its agent, and so keep the key: /run/secrets/build_key belongs to uid 1000 and has mode 0644: it is not the worker's own (uid 973). To keep it from builds, make it a regular file of the worker's own, with mode 0600 or 0400
   ```

   [Keep the file from builds](../workers/credentials.md#keep-the-file-from-builds)
   tells you how to do this for a compose secret or a Kubernetes secret.

3. **Create the `known_hosts` file.** When `WORKER_SSH_KNOWN_HOSTS` names a
   file that does not exist, SSH sources accept the key of a new host. The
   worker warns at startup, and in the log of each build that gets a key. The
   warning prints the path, for example:

   ```text
   WORKER_SSH_KNOWN_HOSTS names /etc/aurcache-worker/ssh/known_hosts, which does not exist. SSH sources accept a host's key on first use until it exists. Create it with `ssh-keyscan <host> > /etc/aurcache-worker/ssh/known_hosts`, or unset the variable. See …
   ```

   Run `ssh-keyscan` for each git host that your packages use. Write its
   output to that path. For a worker in a container, such as a TrueNAS custom
   app, the path is in the container. Write the file into the host directory
   that the container mounts at the directory of that path. A failed scan
   writes an empty file, which refuses every host. Thus the commands write
   to `known_hosts.new` first, and move it to that path only when it is not
   empty:

   ```bash
   ssh-keyscan github.com gitlab.com > known_hosts.new &&
     test -s known_hosts.new &&
     mv known_hosts.new <host directory>/known_hosts
   ```

   See [Host keys](../workers/credentials.md#host-keys).

4. **Let the worker apply the build network policy.** Where the worker cannot
   apply the policy, builds run without it. They can then reach your network
   and the server's API. The worker warns at startup, and adds a line to the
   log of each build:

   ```text
   [worker] network: this build runs without the build network policy. A process in the builds' cgroup reached an address that the policy refuses: this kernel does not match `socket cgroupv2` from the worker's cgroup namespace. Add `cgroup: host` to the worker's compose service (`--cgroupns=host` with `docker run`), or run Linux 6.11 or later, or a stable kernel with the fix (6.6.53 or later on 6.6). See …
   ```

   This cause is the most frequent one for a worker in a container. Add
   `cgroup: host` to the worker's service in the compose file, or
   `--cgroupns=host` to its `docker run` command. Then create the container
   again. TrueNAS SCALE 24.10 runs Linux 6.6.44, which needs this. The
   0.7.0 compose files and `aurcli setup` set it.

   A worker for another architecture under qemu emulation cannot apply the
   policy either. The `aarch64-builder` of the compose file's `--profile arm`
   is such a worker. Its warning names `Protocol not supported` from `nft`.
   For such builds, run a worker of the build's own architecture.

   Other causes, such as a missing `nft`, have other fixes. See
   [When the policy cannot be applied](../workers/split-chroot.md#when-the-policy-cannot-be-applied).

5. **For packages from a local mirror, set `build_local_network` to `off`.**
   A Gitea or Forgejo pull mirror of AUR or GitHub repositories is on your
   local network. Thus, with [`auto`](#local-network), the builds of its
   packages can reach that network, but these packages are not yours. No
   warning tells you.

   Set the setting to `off` on the page of each such package, under
   **Build config**. The **Settings** page sets only the default for every
   package. `BUILD_LOCAL_NETWORK` in the server's environment overrides that
   default, and a package's own value overrides both. See
   [What builds can reach on the network](../workers/split-chroot.md#what-builds-can-reach-on-the-network).

#### Docker worker {#recommended-docker-worker}

This applies to the worker in the hybrid `aurcache` image, and to the native
`aurcache-worker-docker` package.

1. **Make the build directory private.** Root in a build container can leave a
   setuid-root file in the build directory. Another user on the host, or a
   PKGBUILD parse in the hybrid image, can then run that file. The worker warns
   at startup:

   ```text
   BUILD_ARTIFACT_DIR /srv/aurcache/builds (/app/builds in this container) is mode 755: whatever else can reach it can run a setuid file that a build leaves there. On the Docker host, run `chmod 700 /srv/aurcache/builds`, and keep it owned by this worker's user. See …
   ```

   Run the command that the warning gives, on the Docker host. See
   [The build directory](../workers/docker.md#build-directory).

2. **Give the worker's container 40 seconds to stop.** When the worker
   stops, it can take 30 seconds to stop its builds and report them.
   `docker stop` kills a container after 10 seconds unless you set another
   time. The server then queues a build that the worker did not report only
   when it stops hearing of that build. The build's container can also
   continue to run. No warning tells you.

   In the compose file, add `stop_grace_period: 40s` to the service that runs
   the worker. The YAML of a TrueNAS custom app takes the same line. With
   `docker run`, add `--stop-timeout 40`. See
   [How it builds](../workers/docker.md#how-it-builds).

3. **Set `BUILD_ARTIFACT_DIR` to an absolute path.** 0.5's host-mode compose
   file set it to `artifact_cache`, which Docker reads as a volume name.
   Docker and Podman refuse to bind a build's directory inside a volume, so
   builds with this setting did not run on 0.5 either. The worker now warns
   at startup, with a warning that starts with:

   ```text
   BUILD_ARTIFACT_DIR artifact_cache is not an absolute path.
   ```

   Set `BUILD_ARTIFACT_DIR` to a directory on the Docker host, and mount it
   at the path that the warning names. See
   [The build directory](../workers/docker.md#build-directory).

#### Native packages {#recommended-native}

The [chroot worker's steps](#recommended-chroot-worker) apply to the native
worker too.

1. **Make `/etc/aurcache/server.env` and `/etc/aurcache/worker.env` readable
   by root only.** These files hold secrets, such as the database password and
   the enrollment token. The packages now install them with mode `0600`. An
   upgrade keeps a file that you edited, with its mode, and no warning tells
   you. For each of the two files that exists, run `sudo chmod 600` on it.

2. **Worker: remove `/` from the protected-path list.** An entry that is
   `/`, or a path that resolves to it, protects nothing. The sandbox ignores
   it, and writes a warning to the build log:

   ```text
   aurcache-sandbox: warning: `/` in the protected-path list /etc/aurcache/sandbox-protected protects nothing and is ignored. List the directories to protect. See …
   ```

   Name the directories to protect instead. See
   [the sandbox](../setup/native.md#aurcache-build-the-patched-makechrootpkg).

3. **Worker: merge `sandbox-protected.pacnew`.** If you edited
   `/etc/aurcache/sandbox-protected`, the upgrade keeps your file. It writes
   the new default beside it, as `sandbox-protected.pacnew`. The new default
   also protects `/var/lib/aurcache-worker/agent`, which holds the sockets of
   the builds' ssh-agents. Only pacman tells you, at the upgrade. Merge the
   files with `sudo pacdiff` (from `pacman-contrib`), which also finds
   `server.env.pacnew` and `worker.env.pacnew`.

4. **Worker: make the protected-path list readable.** When the build user
   cannot read `/etc/aurcache/sandbox-protected`, the sandbox protects
   nothing. Builds continue, as on 0.6.0. Each build writes a warning to its
   log that names the cause and the fix. For example:

   ```text
   aurcache-sandbox: WARNING: /etc/aurcache/sandbox-protected is, or is reached through, a symlink to nothing, so builds can read every path and connect to every UNIX socket. To fix this, repair or remove the symlink that leads nowhere.
   ```

   The upgrade makes the file readable by everyone when it is a regular
   file. The file lists paths, not secrets, so keep it readable.

   For a symlink to nothing, point the link at a list (recommended). A
   missing list also protects nothing. The default list is in `sandbox-protected.pacnew`, if the upgrade wrote one. It is
   also in the package archive:
   `/var/cache/pacman/pkg/aurcache-worker-0.7.0-*.pkg.tar.zst` from a pacman
   repository, or the cache of your AUR helper, such as
   `~/.cache/paru/clone/aurcache-worker/`. To print the list, run
   `bsdtar -xOf <archive> etc/aurcache/sandbox-protected`.

### What changes

#### Releases and image tags

- **Each component has releases of its own:** the server, the chroot, Docker
  and Kubernetes workers, the sandbox and the CLI. Each has its own version
  and its own git tag, such as `aurcache-server-v0.7.0`. All of them are at
  0.7.0 in this release. The Kubernetes worker is new in this release.
- **Image tags have no `v`.** This release is `:0.7.0`. `:latest` is the
  newest release of each component. See
  [Docker images](../setup/artifacts/docker-images.md).

#### The server

- **The server keeps a copy of the database from before each upgrade**, for
  SQLite and for PostgreSQL. See
  [The copy that the server made](#server-copy).
- **The server removes the build flags that a package cannot choose.** It does
  this at each start. One example is `--noconfirm`, which every worker now
  passes itself. When a package loses a flag that had an effect, such as
  `--cleanbuild`, the activity log says so. See
  [Build flags](../Configuration/build-flags.md).
- **One package at a time can build a package name.** See
  [One package per package name](#one-package-per-package-name).
- **AUR `checkdepends` become dependencies.** At its next update, a package
  gets its AUR `checkdepends` as packages of their own, unless it builds with
  `--nocheck`. Thus new packages can appear after the upgrade.
- **A dependency that is no longer needed stays for a day.** A change to a
  package can leave one of its dependencies unneeded. The server then deletes
  that dependency after `ORPHAN_GRACE` (1 day by default), not at once. The
  removal of a package still deletes at once what only that package needed.
  See
  [Environment variables](../Configuration/environment-variables.md).
- **The server can sign the repository.** Signing is new, and off by default.
  Nothing changes until you set `AURCACHE_SIGN=true`. Then the server signs
  each package and both databases with one OpenPGP key. See
  [Signing the repository](../Configuration/pacman-repo.md#signing-the-repository).
  To go back to 0.6 after that, see [A signed repository](#going-back-signed).
- **The repository file server lists directories.** Open its address in a
  browser to browse the packages. It still hides the names that start with a
  dot, such as `.ca`. See
  [Browse the repository](../Configuration/pacman-repo.md#browse-the-repository).
- **The server has an SSH key for package sources.** It generates the key at
  its first start. When `/app` is not on a volume, the key is in
  `/app/repo/.ssh`. If your own web server serves `/app/repo`, keep
  it from serving the directories whose names start with a dot. See
  [SSH package sources](../Configuration/ssh-sources.md) and
  [Keeping its state across recreates](../workers/hybrid.md#keeping-its-state-across-recreates).

#### How the chroot worker builds

This applies to the `aurcache-worker` image and to the native
`aurcache-worker` package.

- **Builds cannot reach your local network or the server's API.** Each build
  gets a network policy, in nftables. The policy refuses these destinations:
  - private, loopback, link-local and multicast addresses, in IPv4 and IPv6
  - the shared range `100.64.0.0/10`, which Tailscale uses, so builds cannot
    reach the machines of your tailnet
  - the networks of the worker's own interfaces, also public ones, and the
    worker's own machine
  - every port of the server's hosts except the repository's

  The internet stays reachable. One address and port can serve both the
  repository and the API, for example behind one reverse proxy. Builds then
  reach the API too. The
  [`build_local_network` setting](#local-network) and `WORKER_BUILD_ALLOW`
  make exceptions. See
  [What builds can reach on the network](../workers/split-chroot.md#what-builds-can-reach-on-the-network).
- **Where the worker cannot apply the policy, builds run without it.** See
  [the chroot worker's recommendations](#recommended-chroot-worker). To have
  such a worker take no builds instead, set `WORKER_BUILD_FIREWALL=required`.
- **A native worker uses nftables, not iptables.** 0.6.0 added `iptables`
  and `ip6tables` rules that refuse the build user the worker port. It added
  one rule for each address family, or one for each address of the server
  when other traffic uses the same port. 0.7 does not remove them, so they
  stay until the machine reboots. They refuse nothing that the policy
  allows, unless the policy is off.

  `sudo iptables -S OUTPUT | grep -- --uid-owner` shows the rules. To remove
  them, give each line that this prints to `sudo iptables`, with `-D` in
  place of `-A`. Do the same with `ip6tables`.
- **Build code cannot become root.** Before the build, the worker downloads
  the build's dependencies. Then it installs them as root, with no network.
  See [A PKGBUILD that runs `sudo`](#sudo).
- **Builds cannot use io_uring, vsock sockets, the kernel keyring or setuid
  helpers.** The server's PKGBUILD parse cannot use io_uring or vsock either.
  See [vsock](../workers/split-chroot.md#vsock), and
  [A `check()` that needs setuid helpers](#setuid-checks). On a worker under
  qemu emulation, the seccomp filters that refuse these calls do not apply.
  Builds there can open vsock sockets, and the log of each build warns about
  this.
- **The persistent build directory is off by default.** A package with no
  value for `persistent_builddir` now builds from a fresh tree. The tree that
  it kept stays on the worker until reclaim removes it. To keep the default
  of 0.6.0, set `PERSISTENT_BUILDDIR=true` on the server. No page of the web
  UI sets the global value. To set it through the API instead, run
  `aurcli raw PATCH /settings/persistent_builddir --body '{"value": "true"}'`.
- **Resource limits are best effort.** A worker that cannot enforce a limit
  runs builds without it, and keeps the limits that it can enforce. The log of
  each such build names the limit that it runs without. See
  [Resource limits](../workers/split-chroot.md#resource-limits).
- **A `known_hosts` file that exists is the only source of host keys.** When
  `WORKER_SSH_KNOWN_HOSTS` names a file that exists, ssh ignores the system's
  `known_hosts`, host keys in DNS and any `KnownHostsCommand`. It accepts no
  new host. See [Host keys](../workers/credentials.md#host-keys).
- **The build chroot has a UTC timezone.** The worker links its
  `/etc/localtime` to UTC when it creates or refreshes the base. A fresh base
  had no timezone before, and some programs warn or fail without one.

#### How the Docker worker builds

This applies to the hybrid image's embedded worker and to any Docker worker,
from 0.5 or from 0.6. The Docker worker now runs each build with a build
agent, which it puts into the build container. The agent prepares the
container as root, then runs makepkg as an unprivileged user. Most packages
that built before still build, but some things change:

- **Build code has no `sudo`.** The container has no capabilities beyond the
  few that the agent needs, and it sets `no-new-privileges`. See
  [A PKGBUILD that runs `sudo`](#sudo).
- **A failure before makepkg is the worker's, not the package's.** When the
  image upgrade (`pacman -Sy`, then `pacman -Su`) fails, for example because a
  mirror is down, the server ends the build. It queues a new build while the
  package has attempts left, and does not fail the package. When the agent
  cannot install a dependency, the package still fails. When the agent cannot
  fetch a PGP key, it writes this in the build log, and the build continues.
- **Every build starts from a fresh tree.** The persistent build directory
  setting has no effect on this worker.
- **The names of build containers and directories include the worker:**
  `aurcache_build_<worker>_<build>` and `<worker>_<build>`. `<worker>` is the
  start of the worker's fingerprint. Thus two workers on one Docker daemon, or
  in one build directory, do not use the same names. The new worker does not
  remove a container or a directory that an older worker left under the old
  name.
- **The worker creates the build directory with mode `0700`.** The hybrid
  image no longer creates it. A filesystem mounted `noexec` is fine for it.
  See [The build directory](../workers/docker.md#build-directory).
- **When you stop the worker, it stops its builds.** On `SIGTERM`, it removes
  their containers and reports them, and the server queues them again at
  once. This takes up to 30 seconds, which is more than `docker stop` gives by
  default. See [the Docker worker's recommendations](#recommended-docker-worker).
  The hybrid image stops its server at the same time as its worker. Thus the
  worker usually cannot report its builds. The server queues such a build
  again only after the server starts again, when the lease of the build
  expires (`LEASE_TTL`, 60 seconds by default).
- **`/dev/shm` follows the memory limit.** It is as large as `MEMORY_LIMIT`,
  or 2 GiB when you set no limit. The default of Docker is 64 MiB.
- **A custom `BUILDER_IMAGE`** needs pacman, makepkg, gpg and `find`. It does
  not need `sudo` or an `ab` user. An image that worked before still works.
- **The Docker worker now uses `WORKER_GIT_SSH_KEY`**, with the host keys in
  `WORKER_SSH_KNOWN_HOSTS`. The worker checks the key at startup. These causes
  keep it from using the key: no `WORKER_SSH_KNOWN_HOSTS`, a file that is
  missing or unreadable, a passphrase on the key, or no OpenSSH. The worker
  then warns with the fix, and builds without the key. When only the key is
  set, the warning is:

  ```text
  WORKER_GIT_SSH_KEY is set and WORKER_SSH_KNOWN_HOSTS is not, so the worker builds without the SSH key. To use the key, set WORKER_SSH_KNOWN_HOSTS to a file with the host keys of its servers, for example the output of `ssh-keyscan github.com`. If not, unset WORKER_GIT_SSH_KEY.
  ```

  A builder image without `ssh` also builds without the key, and the build
  log says so. See [Build credentials](../workers/docker.md#build-credentials).

The builder image still has `sudo` and the `ab` user. Thus a 0.6 Docker
worker that you did not upgrade yet still builds with it.

## From 0.5 {#from-0-5}

An instance set up from the 0.5 docs upgrades when you pull the new image.
The `aurcache` image is now the [hybrid image](../workers/hybrid.md): the
server and an embedded Docker worker. That worker builds each package in a
container, as 0.5 did, with the changes in
[How the Docker worker builds](#how-the-docker-worker-builds). This section
tells you what to do before the upgrade, and what to expect after it.

After this section, read [From 0.6](#from-0-6). Its upgrade steps pull the
AURCache image and start the new release. Of these steps, skip the backup,
which [Back up](#back-up-0-5) replaces.

### Before

#### Back up (recommended) {#back-up-0-5}

The upgrade converts the database once, and 0.5 does not start on the
result. A backup of your own also keeps the repository, which
[the server's copy](#server-copy) does not. The 0.5 compose file keeps both in
`./aurcache`. With PostgreSQL, `./aurcache/db` is the data directory of the
running database container. Thus stop both services before you copy the
directory. The backup goes into a new directory, as
[Backing up](#backing-up) explains:

```bash
docker compose stop &&
  sudo mkdir -m 700 aurcache-backup-0.7 &&
  sudo cp -a ./aurcache aurcache-backup-0.7/
```

To keep the database running instead, dump it as
[Backing up](#backing-up) shows. A TrueNAS custom app keeps its data in the
host paths of its YAML, not in `./aurcache`. Back it up as
[Backing up](#backing-up) shows, with the commands for a setup without a
compose file. That section also tells you to pin PostgreSQL first.

To go back to 0.5, remove the containers. Then move `./aurcache` aside, as
`./aurcache-0.7`. Then copy the backup in its place. The commands first check
that the backup exists, and that `./aurcache-0.7` does not. Otherwise they
change nothing, and the services keep running:

```bash
sudo test -d aurcache-backup-0.7/aurcache &&
  sudo test ! -e ./aurcache-0.7 &&
  docker compose down &&
  sudo mv -T ./aurcache ./aurcache-0.7 &&
  sudo cp -a aurcache-backup-0.7/aurcache ./aurcache
```

Then set the image of the `aurcache` service to the 0.5.0 tag that you used
before: `ghcr.io/lukas-heiligenbrunner/aurcache:v0.5.0` on amd64, or
`:v0.5.0-aarch64` on ARM64. Keep the PostgreSQL tag that you pinned. If you
changed `DB_PWD` to the plain password, set the percent-encoded password
again. 0.5 puts `DB_PWD` into a URL as written. Then run
`docker compose up -d`.

`docker compose down` keeps the anonymous volumes of the 0.7 image. They hold
the identity of the embedded worker and its caches. `docker volume prune`
removes them, with every other anonymous volume that no container uses.

#### Pin PostgreSQL (recommended) {#pin-postgresql}

The 0.5 compose file runs `postgres:latest`, which is now version 18 or
later. These versions do not start on the data that an earlier version wrote
at `/var/lib/postgresql/data`. This happens at any pull of `postgres:latest`,
with or without an AURCache upgrade. To prevent it, change the database's
image to the version of its data. Then pull the database's image only.

`sudo cat ./aurcache/db/PG_VERSION` gives the version, `17` for most setups.
Pin the Debian release `bookworm` too, which wrote the data of most 0.5
setups:

```yaml
  aurcache_database:
    image: postgres:17-bookworm
```

```bash
docker compose pull aurcache_database
```

Do not pull the AURCache image yet. [The upgrade steps](#from-0-6) pull it
and start the services. Before them, read the rest of this section, because
some settings take effect at the first start.

On a TrueNAS custom app, pin PostgreSQL before you make a backup. When you
save the app's YAML, TrueNAS deploys the app again, and the server starts
again. A backup made before the pin does not have what the server changes
after it.

To pin PostgreSQL on TrueNAS, edit the app's YAML in the TrueNAS web
interface. The volume that the database mounts at `/var/lib/postgresql/data`
names a host path. To read the version, run
`sudo cat <host path>/PG_VERSION` in the TrueNAS shell. Then set the tag of
the `postgres` image in the YAML. TrueNAS then pulls that image, but not the
AURCache image, which [the upgrade steps](#from-0-6) pull.

Another Debian release can have written the data. The server then warns at
each start that a collation version changed. The warning gives the `REINDEX`
command that fixes it. To move the data to a newer PostgreSQL, use
`pg_upgrade`, or a dump and a restore.

### On the first start

The log tells you what the server does. Nothing needs an answer.

- **The server converts the database.** Build flags become `makepkg` flags. The
  server removes the flags of `paru`, and the non-interactive flags that every
  worker now passes itself. Thus the default of 0.5 leaves none (see
  [Build flags](../Configuration/build-flags.md)). Build logs move out of the
  database into `/app/repo/.build_logs`. The server creates the CA of the
  worker protocol in `/app/repo/.ca`.
- **Packages get the name of their package base.** 0.5 stored an AUR package
  under the name that you added it by. A split package gets the name of the
  base that it builds from. Two packages can become one: two names of one
  base, or a package added twice. The server then keeps the package that it
  built last, and moves the files of the other to it. The log has a warning
  for each merge, and for each pair that it leaves for you to choose between.
- **The server records dependencies.** 0.5 built the AUR dependencies of a
  package inside the build of that package. Now they become packages of their
  own, which build first and which the repository publishes. This runs in the
  background, and shows as an operation in progress.
- **Builds that 0.5 had queued wait for their dependencies.** The server marks
  a build that 0.5 ran when it stopped as interrupted, and runs it again.
- **The server rebuilds out-of-date packages.** A version check now queues a
  rebuild when it finds a package out of date (`BUILD_ON_NEW_VERSION`).
  Scheduled updates run daily (`AUTO_UPDATE_SCHEDULE`). 0.5 did neither by
  default. A package that 0.5 showed as out of date builds within minutes. To
  keep the behaviour of 0.5, set `BUILD_ON_NEW_VERSION=false` and
  `AUTO_UPDATE_SCHEDULE=@never`.

### Settings

- **CPU and memory limits, and the number of concurrent builds**, from the
  settings page of 0.5, become settings of the embedded worker. They are on
  its page under **Workers**. When one package sets such a limit, the server
  drops it, because the limits of a worker are its own. The log names each
  one. `CPU_LIMIT`, `MEMORY_LIMIT` and `MAX_CONCURRENT_BUILDS` in the compose
  file apply as before.
- **The builder image setting is gone.** The worker uses
  `aurcache-builder-v2`. A `BUILDER_IMAGE` in the compose file still applies.
  If it names `aurcache-builder`, the image of 0.5, remove it (recommended).
  That image gets no more updates, and no warning tells you.
- **The server keeps the job timeout**, globally and for each package.
- **`DB_PWD` is the password itself.** 0.5 needed a password with `@` or `:`
  to be percent-encoded. When PostgreSQL refuses such a password, the server
  logs in with it decoded, and warns:

  ```text
  DB_PWD looks percent-encoded. AURCache encodes it itself, so set the plain password. AURCache logged in with DB_PWD decoded. See …
  ```

  Set the plain password, the same as `POSTGRES_PASSWORD` (recommended).
- **A schedule in the seconds-first syntax of 0.5 still works.** In
  `AUTO_UPDATE_SCHEDULE` or `MIRROR_RANK_SCHEDULE`, 0.7 reads it as the
  five-field schedule that it means. The activity log then shows "Schedule in
  old syntax", with the fix, for example:

  ```text
  the auto update schedule "0 0 * * * *" is in the old seconds-first syntax and is read as `0 * * * *`; write it that way
  ```

### Clients and the repository

pacman clients need no change: the URL, the name and the layout of the
repository stay the same. The repository directory now also holds
`.build_logs`, `.ca` and `.ssh`, which the server never serves. `.ca` holds
the private key of the CA, and `.ssh` the SSH key for private package sources.
If your own web server or mirror serves `./aurcache/repo`, omit the
directories whose names start with a dot (recommended).

Scripts that use the HTTP API of 0.5 need changes. For example,
`/package/<id>` is now `/package/<pkgbase>`, the builds of a package are under
it, as `/package/<pkgbase>/build/<number>`, and `/activity` is now `/log`.
[`aurcli`](../cli/index.md) covers the common calls.

### Other architectures

Packages for `aarch64` and `armv7h` build as before, through the qemu/binfmt
handlers of the host. See
[the Docker worker](../workers/docker.md#other-architectures).

### Afterwards

The hybrid image keeps an existing setup running. When convenient, move to a
server and a separate worker. See
[Migrating](../workers/hybrid.md#migrating).

## Backing up before an upgrade {#backing-up}

A backup of your own keeps the repository too, which
[the server's copy](#server-copy) does not. It needs no free space beside the
database, and no PostgreSQL privilege. The backup holds secrets, so the
commands below put it in a new directory that only you can read,
`aurcache-backup-0.7`. When that directory exists already, `mkdir` fails, and
the commands after it do not run. Thus a backup never writes into an earlier
one. To make a new backup, first move the earlier one to another name.

In the TrueNAS shell, run each `docker` command of this page with `sudo`. The
TrueNAS admin user is not in the `docker` group. The commands below make the
backup in the working directory, which is on the boot pool at first. Thus,
before them, `cd` to a dataset under `/mnt/<pool>`. The admin user must be
able to write to that dataset.

On TrueNAS, when the app runs `postgres:latest`, first
[pin PostgreSQL](#pin-postgresql). Saving the app's YAML for the pin starts
the server again. A backup made before the pin does not have what the server
changes after it.

1. Stop the server, so that the database and the repository agree. With
   PostgreSQL, keep the database running.
   - Compose: `docker compose stop aurcache`.
   - Without a compose file, as in a TrueNAS custom app:
     `docker stop <server container>`. `docker ps` shows the name of the
     container.
   - Native: when `pacman.conf` on this machine lists the repository of
     this instance, first run `sudo pacman -Syuw`. pacman cannot sync while
     the server is stopped. `sudo pacman -Syuw` syncs the databases, and
     downloads the upgrades of the packages from pacman repositories. It
     installs nothing. Then run `sudo systemctl stop aurcache`.
2. Copy the database and the repository into a new backup directory. If you
   restore the database without the repository, `repo.db` and the database do
   not agree on which packages the repository publishes.
   - SQLite in a container: copy the whole `/app/db` directory from the
     stopped container. The `-wal` file beside the database can hold changes
     that are not in `db.sqlite` yet. With a compose file, run:

     ```bash
     mkdir -m 700 aurcache-backup-0.7 &&
       docker compose cp aurcache:/app/db aurcache-backup-0.7/db &&
       docker compose cp aurcache:/app/repo aurcache-backup-0.7/repo
     ```

     Without one:

     ```bash
     mkdir -m 700 aurcache-backup-0.7 &&
       docker cp <server container>:/app/db aurcache-backup-0.7/db &&
       docker cp <server container>:/app/repo aurcache-backup-0.7/repo
     ```

   - SQLite in a native install: copy the whole `/var/lib/aurcache/db`
     directory to a directory outside `/var/lib/aurcache`:

     ```bash
     sudo mkdir -m 700 /root/aurcache-backup-0.7 &&
       sudo cp -a /var/lib/aurcache/db /var/lib/aurcache/repo /root/aurcache-backup-0.7/
     ```

   - PostgreSQL: dump the server's own database with `pg_dump`, as
     `DB_USER`. In the compose files of 0.5 and 0.6, this is `aurcache`, the
     `POSTGRES_USER` of the database container. If your `DB_USER` is
     different, replace `aurcache` in the commands. Replace `<DB_NAME>` with
     the value of `DB_NAME` in the server's compose file or environment:
     - `aurcache` in a compose file that 0.6 made, with `aurcli setup compose`
       or the quick start
     - `postgres` when the server has no `DB_NAME`, as in the 0.5 compose
       file.

     AURCache decodes `DB_NAME` as part of a URL, but `pg_dump` and `psql`
     need the decoded name: for `team%20builds`, give `team builds`.

     With a compose file:

     ```bash
     mkdir -m 700 aurcache-backup-0.7 &&
       docker compose exec -T aurcache_database pg_dump -U aurcache -d <DB_NAME> > aurcache-backup-0.7/db.sql &&
       docker compose cp aurcache:/app/repo aurcache-backup-0.7/repo
     ```

     Without one, use the names of the database container and of the server
     container:

     ```bash
     mkdir -m 700 aurcache-backup-0.7 &&
       docker exec <database container> pg_dump -U aurcache -d <DB_NAME> > aurcache-backup-0.7/db.sql &&
       docker cp <server container>:/app/repo aurcache-backup-0.7/repo
     ```

     A native install can use a PostgreSQL outside a container. Replace
     `<host>` with the host of `DB_HOST`, and `<port>` with its port. When
     `DB_HOST` names no port, the port is `5432`. `pg_dump` asks for the
     password, `DB_PWD`:

     ```bash
     sudo sh -c 'mkdir -m 700 /root/aurcache-backup-0.7 &&
       pg_dump -h <host> -p <port> -U <DB_USER> -d <DB_NAME> > /root/aurcache-backup-0.7/db.sql &&
       cp -a /var/lib/aurcache/repo /root/aurcache-backup-0.7/'
     ```

     A `pg_dump` that fails can leave an empty or a partial file. A dump of
     another database has no AURCache tables. Thus check the dump. For a
     complete dump of AURCache's database, this command prints
     `-- PostgreSQL database dump complete`:

     ```bash
     grep -q 'CREATE TABLE public.seaql_migrations' aurcache-backup-0.7/db.sql &&
       tail -n 10 aurcache-backup-0.7/db.sql | grep 'PostgreSQL database dump complete'
     ```

     For a native install:

     ```bash
     sudo grep -q 'CREATE TABLE public.seaql_migrations' /root/aurcache-backup-0.7/db.sql &&
       sudo tail -n 10 /root/aurcache-backup-0.7/db.sql | grep 'PostgreSQL database dump complete'
     ```

     When the command prints nothing, read the error of `pg_dump`. Then check
     `DB_NAME`. Move that backup directory to another name. Then make the
     backup again.
3. Upgrade, and start the new release. The server stays stopped until then.
   - If you came from [Back up](#back-up-0-5) of 0.5, continue at
     [Pin PostgreSQL](#pin-postgresql). That section then sends you to the
     upgrade steps. On TrueNAS, the pin comes before the backup. Thus
     continue after that section, at
     [On the first start](#on-the-first-start).
   - Otherwise, continue at step 2 of the [upgrade steps](#upgrade-steps).
     With a compose file, on TrueNAS and in a native install, these steps
     start the new release.
   - Without a compose file or TrueNAS, start a container of the new image
     yourself, for example with `docker run`.

## Going back to an earlier release {#going-back}

An earlier server cannot use the database that a later one changed. 0.6.0
does not start on a database that 0.7.0 opened, and its log says that a
migration file is missing. To go back to 0.5 from the backup of
[Back up](#back-up-0-5), use the commands of that section. To go back in
other cases, do these steps:

1. Stop the server. With PostgreSQL, keep the database running. With a
   compose file, run `docker compose stop aurcache`, not
   `docker compose down`.
2. Restore [the copy that the server made](#server-copy), or
   [your own backup](#your-own-backup).
3. [Start the earlier release](#starting-the-earlier-release).

In the TrueNAS shell, run each `docker` command of this section with `sudo`.
The TrueNAS admin user is not in the `docker` group. Run the commands in the
directory that holds the backup.

Without a compose file, some commands below run a new container with
`--volumes-from <server container>`. That container gets the volumes and the
host paths of the server's container, but not the files in the container
itself. Thus these commands need `/app/repo` on a volume or a host path, and
with SQLite also `/app/db`. Each compose file of AURCache mounts them, or all
of `/app`. To list the mounts, run
`docker inspect -f '{{range .Mounts}}{{println .Destination}}{{end}}' <server container>`.

When the list has neither `/app` nor a directory that the commands need, that
directory is in the container itself. A new container does not have it, so
the commands fail, and change nothing in it. The container of the earlier
release does not have it either. In that case, create that container with a
volume for each such directory. Before its first start, copy the backup into
it with `docker cp`, for example
`docker cp aurcache-backup-0.7/repo/. <new container>:/app/repo/`.

### A signed repository {#going-back-signed}

If you set `AURCACHE_SIGN` under 0.7, also do the steps below. Do step 1
before you start the earlier release. 0.6.0 does not sign, and it keeps the
signatures that 0.7 wrote:

- When 0.6.0 publishes a package, it writes `repo.db` again. The signature of
  the 0.7 database stays beside it.
- When 0.6.0 builds a package again under the same file name, it replaces the
  package. The signature that 0.7 made of the earlier file stays beside it.

pacman refuses a signature that does not match, even with
`SigLevel = Optional TrustAll`. It then refuses the repository or the
package.

1. On the server, restore the repository from your backup, made before the
   upgrade, as [The repository](#the-repository) shows. This is the
   recommended step, because the backup has no signatures. Thus no signature
   of 0.7 stays, also not the signature of a package that 0.6.0 builds again.

   Alternatively, delete every signature in the architecture directories of
   the repository. These are the signatures of the databases, and of the
   packages (`*.pkg.tar.*.sig`). The packages then have no signatures, as
   0.6 publishes them. With a compose file, run:

   ```bash
   docker compose run --rm --no-deps --entrypoint sh aurcache -c 'rm -f /app/repo/*/*.sig'
   ```

   Without a compose file, give the same `sh -c` string to `docker run`, as
   in [The copy that the server made](#server-copy). In a native install,
   run:

   ```bash
   sudo sh -c 'rm -f /var/lib/aurcache/repo/*/*.sig'
   ```

2. On each client, do steps 2 and 3 of
   [Disabling signing](../Configuration/pacman-repo.md#disabling-signing).
   They end with this command, where `<repo>` is the name of the repository,
   `repo` by default:
   `sudo rm -f "$(pacman-conf DBPath)/sync/<repo>.db.sig" "$(pacman-conf DBPath)/sync/<repo>.files.sig" && sudo pacman -Syy`.

### The copy that the server made {#server-copy}

Before a start changes the schema of the database, the server copies the
database. It does this for SQLite and for PostgreSQL. The log names the copy,
and tells you how to go back to it.

The copy holds only the database. `repo.db` and the package files keep what
the later release published, so the database and the repository then
disagree. A build replaces such an entry only when it builds the same version
of the package. Every other entry of the later release stays in `repo.db`,
also for a package that the restored database does not have. To remove these
entries, also restore the repository from your own backup, made before the
upgrade, as [The repository](#the-repository) shows.

- SQLite: the copy is the file `db/<DB_NAME>.before-<migration>`, beside the
  database. `DB_NAME` is `db.sqlite` unless you set it. Move the copy to
  `db/<DB_NAME>`. Then delete `db/<DB_NAME>-wal` and `db/<DB_NAME>-shm`,
  which SQLite would otherwise apply to the file. Move the copy rather than
  copy it, so that the next upgrade makes a new copy.

  Stop the server first. In the commands below, replace `<migration>` with
  the name that the log gives. When the copy does not exist, `mv` fails, and
  the commands delete nothing. With a compose file:

  ```bash
  docker compose run --rm --no-deps --entrypoint sh aurcache -c \
    'cd /app/db && mv db.sqlite.before-<migration> db.sqlite && rm -f db.sqlite-wal db.sqlite-shm'
  ```

  Without one, use the names of the server's container and of its image,
  which `docker ps -a` shows:

  ```bash
  docker run --rm --volumes-from <server container> --entrypoint sh <server image> -c \
    'cd /app/db && mv db.sqlite.before-<migration> db.sqlite && rm -f db.sqlite-wal db.sqlite-shm'
  ```

  In a native install:

  ```bash
  sudo sh -c 'cd /var/lib/aurcache/db && mv db.sqlite.before-<migration> db.sqlite && rm -f db.sqlite-wal db.sqlite-shm'
  ```

  The copy needs room in `db/` for a file as large as the database.
- PostgreSQL: the copy is the database `<DB_NAME>_before_<migration>`, on the
  same server. To go back, set `DB_NAME` to the copy, percent-encoded as the
  log shows it. To make the copy, the server needs these:
  - the `CREATEDB` privilege for `DB_USER`
  - `DB_USER` can connect to the `postgres` database (`template1` when
    `DB_NAME` is `postgres`)
  - no other session connected to the database

  The copy does not keep the settings made with `ALTER DATABASE ... SET`, such
  as `search_path`. Apply them to the copy again before you use it.

Then [start the earlier release](#starting-the-earlier-release).

When the copy fails, the log says why, and the upgrade continues without a
copy. A start after a failed upgrade keeps the copy that it finds. The first
attempt of the upgrade made that copy, so it is older than the database if
the server ran since then.

The server commits each migration separately, so an upgrade can stop part
way. The next start then copies a database that no release ran on. After such
an upgrade, go back to the oldest of its copies. That is the copy before the
first migration that the upgrade applied.

The server does not remove the copies. When the upgrade works, you can delete
them: the file in `db/`, or, for PostgreSQL, the copy with `DROP DATABASE`.

### Your own backup

First stop the server, as [Going back](#going-back) shows. Restore the
database first. Then restore the repository. Last,
[start the earlier release](#starting-the-earlier-release). The SQLite
commands use the default `DB_NAME`, `db.sqlite`. In the PostgreSQL commands,
replace `<DB_NAME>` with the database that you dumped, as in
[Backing up](#backing-up).

Also remove the copies that the server made after the backup. Otherwise the
next upgrade can find such a copy, and keep it in place of a copy of the
restored database. The SQLite commands move them aside with the database. For
PostgreSQL, delete them after the restore. The backup can hold older copies,
and brings them back. No upgrade of the restored database uses them.

#### SQLite

The commands first check that the backup is a SQLite database: its first
bytes, and `PRAGMA quick_check` where `sqlite3` is available. SQLite applies
the `-wal` file to the database when it opens it. Thus `quick_check` runs on
a copy of `db.sqlite` and its `-wal` file, in a temporary directory. The
`aurcache-server` image has no `sqlite3`, so in it the check finds only an
empty file or a file of another type.

Then the commands move `db.sqlite`, its `-wal` and `-shm` files and the
server's copies into a new directory, `aurcache-db-0.7`, beside them. The
copies are `db.sqlite.before-<migration>`, and `db.sqlite.pre-upgrade` from
0.6.0. Then the commands copy the backup in, and print the names of the files
that they moved aside. When the check fails, or when `aurcache-db-0.7`
exists, they move nothing. With a compose file:

```bash
test -f aurcache-backup-0.7/db/db.sqlite &&
  docker compose run --rm --no-deps -v "$PWD/aurcache-backup-0.7/db:/backup:ro" --entrypoint sh aurcache -c '
    head -c 16 /backup/db.sqlite | tr "\0" "\n" | grep -qx "SQLite format 3" &&
    if command -v sqlite3 > /dev/null; then
      chk=$(mktemp -d) && trap "rm -rf $chk" EXIT && cp /backup/db.sqlite "$chk" &&
      if [ -e /backup/db.sqlite-wal ]; then cp /backup/db.sqlite-wal "$chk"; fi &&
      sqlite3 "$chk/db.sqlite" "PRAGMA quick_check" | grep -qx ok
    fi &&
    cd /app/db && mkdir -m 700 aurcache-db-0.7 &&
    find . -maxdepth 1 -name "db.sqlite*" -exec mv -t aurcache-db-0.7 {} + &&
    cp -R /backup/. . && ls aurcache-db-0.7'
```

Without one, use the names of the server's container and of its image, which
`docker ps -a` shows. A backup that `sudo docker cp` made belongs to root, so
the first check runs `test` with `sudo`:

```bash
sudo test -f aurcache-backup-0.7/db/db.sqlite &&
  docker run --rm --volumes-from <server container> -v "$PWD/aurcache-backup-0.7/db:/backup:ro" --entrypoint sh <server image> -c '
    head -c 16 /backup/db.sqlite | tr "\0" "\n" | grep -qx "SQLite format 3" &&
    if command -v sqlite3 > /dev/null; then
      chk=$(mktemp -d) && trap "rm -rf $chk" EXIT && cp /backup/db.sqlite "$chk" &&
      if [ -e /backup/db.sqlite-wal ]; then cp /backup/db.sqlite-wal "$chk"; fi &&
      sqlite3 "$chk/db.sqlite" "PRAGMA quick_check" | grep -qx ok
    fi &&
    cd /app/db && mkdir -m 700 aurcache-db-0.7 &&
    find . -maxdepth 1 -name "db.sqlite*" -exec mv -t aurcache-db-0.7 {} + &&
    cp -R /backup/. . && ls aurcache-db-0.7'
```

In a native install, `sqlite3` is always available, because pacman depends on
it through gnupg:

```bash
sudo sh -c '
  head -c 16 /root/aurcache-backup-0.7/db/db.sqlite | tr "\0" "\n" | grep -qx "SQLite format 3" &&
  chk=$(mktemp -d /root/aurcache-check.XXXXXX) && trap "rm -rf $chk" EXIT &&
  cp /root/aurcache-backup-0.7/db/db.sqlite "$chk" &&
  if [ -e /root/aurcache-backup-0.7/db/db.sqlite-wal ]; then cp /root/aurcache-backup-0.7/db/db.sqlite-wal "$chk"; fi &&
  sqlite3 "$chk/db.sqlite" "PRAGMA quick_check" | grep -qx ok &&
  cd /var/lib/aurcache/db && mkdir -m 700 aurcache-db-0.7 &&
  find . -maxdepth 1 -name "db.sqlite*" -exec mv -t aurcache-db-0.7 {} + &&
  cp -a /root/aurcache-backup-0.7/db/. . && ls aurcache-db-0.7'
```

If the earlier release does not start on the restored database, stop it.
Then move the files of `aurcache-db-0.7` to `db/`, in place of the restored
ones. Also restore the repository of the later release, as the end of
[The repository](#the-repository) shows. Then run the later release again.
With a compose file:

```bash
docker compose run --rm --no-deps --entrypoint sh aurcache -c \
  'cd /app/db && test -d aurcache-db-0.7 && rm -f db.sqlite* && mv aurcache-db-0.7/* . && rmdir aurcache-db-0.7'
```

Without a compose file, give the same `sh -c` string to `docker run`, as
above. In a native install:

```bash
sudo sh -c 'cd /var/lib/aurcache/db && test -d aurcache-db-0.7 && rm -f db.sqlite* && mv aurcache-db-0.7/* . && rmdir aurcache-db-0.7'
```

When the earlier release runs, you can delete `aurcache-db-0.7`.

#### PostgreSQL

Restore the dump into the database that you dumped. `DB_USER`, the owner of
that database, runs the restore, as in the commands below. The commands first
check that the dump is a complete dump of AURCache's database. When it is not,
they print nothing and change nothing.

psql then checks that the database has tables that only AURCache has. When
it does not, for example because `<DB_NAME>` names another database, psql
stops with `relation "public.package_vcs_sources" does not exist`. psql runs
the whole input in one transaction, so an error changes nothing.

Then psql empties the `public` schema of the database, and runs the dump.
Without this step, a dump of 0.5 cannot replace its tables, because the
tables that later releases add refer to them. This restore expects only
AURCache's tables in the database, as in the compose files of AURCache. With a
compose file:

```bash
grep -q 'CREATE TABLE public.seaql_migrations' aurcache-backup-0.7/db.sql &&
  tail -n 10 aurcache-backup-0.7/db.sql | grep -q 'PostgreSQL database dump complete' &&
  echo 'SELECT 1 FROM public.package_vcs_sources, public.worker_settings, public.seaql_migrations LIMIT 0; DROP SCHEMA public CASCADE; CREATE SCHEMA public AUTHORIZATION CURRENT_USER; GRANT USAGE ON SCHEMA public TO PUBLIC;' |
  cat - aurcache-backup-0.7/db.sql |
  docker compose exec -T aurcache_database psql -U aurcache -d <DB_NAME> -1 -v ON_ERROR_STOP=1 -f -
```

Without one, use the name of the database container:

```bash
grep -q 'CREATE TABLE public.seaql_migrations' aurcache-backup-0.7/db.sql &&
  tail -n 10 aurcache-backup-0.7/db.sql | grep -q 'PostgreSQL database dump complete' &&
  echo 'SELECT 1 FROM public.package_vcs_sources, public.worker_settings, public.seaql_migrations LIMIT 0; DROP SCHEMA public CASCADE; CREATE SCHEMA public AUTHORIZATION CURRENT_USER; GRANT USAGE ON SCHEMA public TO PUBLIC;' |
  cat - aurcache-backup-0.7/db.sql |
  docker exec -i <database container> psql -U aurcache -d <DB_NAME> -1 -v ON_ERROR_STOP=1 -f -
```

With a PostgreSQL outside a container, give `psql` the same `<host>`,
`<port>`, user and database as `pg_dump`. Arch Linux has the `pg_dump` and
`psql` of the newest major version only, in `postgresql-libs`. `pg_dump` 17
and later write `SET transaction_timeout = 0;`, which PostgreSQL 16 and
older refuse. Thus the commands remove that line:

```bash
sudo grep -q 'CREATE TABLE public.seaql_migrations' /root/aurcache-backup-0.7/db.sql &&
  sudo tail -n 10 /root/aurcache-backup-0.7/db.sql | grep -q 'PostgreSQL database dump complete' &&
  echo 'SELECT 1 FROM public.package_vcs_sources, public.worker_settings, public.seaql_migrations LIMIT 0; DROP SCHEMA public CASCADE; CREATE SCHEMA public AUTHORIZATION CURRENT_USER; GRANT USAGE ON SCHEMA public TO PUBLIC;' |
  sudo cat - /root/aurcache-backup-0.7/db.sql |
  grep -v '^SET transaction_timeout' |
  psql -h <host> -p <port> -U <DB_USER> -d <DB_NAME> -1 -v ON_ERROR_STOP=1 -f -
```

On PostgreSQL 14 and older, a superuser owns the schema `public`, unless
`DB_USER` is a superuser. The restore then fails with
`must be owner of schema public`, and changes nothing. In that case, run
`ALTER SCHEMA public OWNER TO <DB_USER>;` in `<DB_NAME>` as a superuser.
Then run the restore again.

An empty database has no AURCache tables either, so the restore refuses it
too. To restore into an empty database, such as a new one, give psql the dump
alone. With a compose file:

```bash
docker compose exec -T aurcache_database psql -U aurcache -d <DB_NAME> -1 -v ON_ERROR_STOP=1 -f - < aurcache-backup-0.7/db.sql
```

If the command printed nothing or an error, stop here. Keep the server's
copies.

Then delete the copies that the server made, the databases
`<DB_NAME>_before_<migration>`. The first command lists the copies of
`<DB_NAME>`, and of no other database. The second command deletes one of
them:

```bash
docker compose exec aurcache_database psql -U aurcache -d <DB_NAME> -Atc "SELECT datname FROM pg_database WHERE starts_with(datname, '<DB_NAME>_before_m') AND substr(datname, length('<DB_NAME>_before_m') + 1) ~ '^[0-9]{8}_'"
docker compose exec aurcache_database dropdb -U aurcache <copy>
```

Without a compose file, use `docker exec <database container>` in place of
`docker compose exec aurcache_database`. With a PostgreSQL outside a
container, give the same `<host>` and `<port>` as to `pg_dump`:

```bash
psql -h <host> -p <port> -U <DB_USER> -d <DB_NAME> -Atc "SELECT datname FROM pg_database WHERE starts_with(datname, '<DB_NAME>_before_m') AND substr(datname, length('<DB_NAME>_before_m') + 1) ~ '^[0-9]{8}_'"
dropdb -h <host> -p <port> -U <DB_USER> --maintenance-db=<DB_NAME> <copy>
```

For a long `DB_NAME`, the first command does not list the copies. Take their
names from the log of each upgrade instead.

#### The repository

Replace the repository with your backup of it. A later release can have
added files and directories that the backup does not have, such as the
directory of a new architecture. Thus the commands do not copy the backup
over the repository. They first check that the backup has the repository.
When it does not, they change nothing.

In a container, the commands copy the repository aside, to a new directory
`aurcache-repo-0.7`, which needs room for the whole repository. Then they
empty the repository, except `.ssh` and `.ca`, and copy the backup into it.
`.ssh` and `.ca` exist in the repository when `/app` is not on a volume, as
in a hybrid image set up from 0.5. `.ssh` holds the SSH key for private
package sources, which your git hosts know. `.ca` holds the CA of the
workers, and the signing key, `signing-key.asc`. When
`aurcache-repo-0.7/repo` exists, the commands change nothing. With a compose
file:

```bash
test -d aurcache-backup-0.7/repo &&
  test ! -e aurcache-repo-0.7/repo &&
  mkdir -p -m 700 aurcache-repo-0.7 &&
  docker compose cp aurcache:/app/repo aurcache-repo-0.7/repo &&
  docker compose run --rm --no-deps --entrypoint sh aurcache -c 'find /app/repo -mindepth 1 -maxdepth 1 ! -name .ssh ! -name .ca -exec rm -rf {} +' &&
  docker compose cp aurcache-backup-0.7/repo/. aurcache:/app/repo/
```

Without one, use the names of the server's container and of its image:

```bash
sudo test -d aurcache-backup-0.7/repo &&
  test ! -e aurcache-repo-0.7/repo &&
  mkdir -p -m 700 aurcache-repo-0.7 &&
  docker cp <server container>:/app/repo aurcache-repo-0.7/repo &&
  docker run --rm --volumes-from <server container> --entrypoint sh <server image> -c 'find /app/repo -mindepth 1 -maxdepth 1 ! -name .ssh ! -name .ca -exec rm -rf {} +' &&
  docker cp aurcache-backup-0.7/repo/. <server container>:/app/repo/
```

`docker compose cp` and `docker cp` need the server's container, stopped.
Thus do not remove that container, for example with `docker compose down`.

In a native install, the commands move the repository aside, to
`/var/lib/aurcache/repo-0.7`. Then they copy the backup in its place:

```bash
sudo test -d /root/aurcache-backup-0.7/repo &&
  sudo mv -T /var/lib/aurcache/repo /var/lib/aurcache/repo-0.7 &&
  sudo cp -a /root/aurcache-backup-0.7/repo /var/lib/aurcache/repo
```

If the earlier release does not start on the restored database, stop it.
Then restore the repository of the later release, after its database. With
a compose file:

```bash
test -d aurcache-repo-0.7/repo &&
  docker compose run --rm --no-deps --entrypoint sh aurcache -c 'find /app/repo -mindepth 1 -maxdepth 1 ! -name .ssh ! -name .ca -exec rm -rf {} +' &&
  docker compose cp aurcache-repo-0.7/repo/. aurcache:/app/repo/
```

Without a compose file, use the `docker run` and `docker cp` commands of the
restore, with `aurcache-repo-0.7/repo/.` in place of
`aurcache-backup-0.7/repo/.`. In a native install:

```bash
sudo test -d /var/lib/aurcache/repo-0.7 &&
  sudo rm -rf /var/lib/aurcache/repo &&
  sudo mv -T /var/lib/aurcache/repo-0.7 /var/lib/aurcache/repo
```

When the earlier release runs, you can delete `aurcache-repo-0.7` or
`/var/lib/aurcache/repo-0.7`. In a container, the repository kept `.ssh` and
`.ca`, so it still has the keys.

### Starting the earlier release {#starting-the-earlier-release}

0.6.0 has no `AURCACHE_REPO_NAME`. It always names the repository `repo`,
and creates an empty `repo.db` where there is none. If 0.7 used another name,
restore the repository from your backup, which has `repo.db`. Without a
backup, rename the databases to `repo` before the start, as
[Repository name](../Configuration/environment-variables.md#repository-name)
shows. Then set the section of the repository to `[repo]` again, in the
`pacman.conf` of each client. To keep the other name, stay on 0.7.

To start the earlier release, do the step for your setup. The image tag of
0.6.0 is `:v0.6.0`.

- Compose: set the image tag of the server's service to the earlier release.
  Then run `docker compose up -d`.
- TrueNAS custom app: set the image tag in the app's YAML. When you save the
  YAML, TrueNAS deploys the app with the earlier release.
- Without a compose file: remove the server's container. Then create a
  container of the earlier image, with the same volumes, host paths and
  environment, for example with `docker run`.
- Native packages: install the earlier version of each AURCache package, as
  below. Then run `sudo systemctl start aurcache`. Also restart each worker
  that you downgraded, such as with `sudo systemctl restart aurcache-worker`.

`aurcache-sandbox` can stay at its version: `aurcache-server` 0.6.0-7
requires `aurcache-sandbox>=0.6.0`. An older package of `aurcache-server`
0.6.0 requires `aurcache-sandbox` 0.6.0. If you install such a package,
install `aurcache-sandbox` 0.6.0 too.

pacman keeps the archives of a pacman repository in `/var/cache/pacman/pkg`.
An AUR helper keeps them in its own cache, such as
`~/.cache/paru/clone/<package>/`. The cache can hold several builds of 0.6.0,
such as `0.6.0-6` and `0.6.0-7`. For each package, give pacman one file, with
the highest number after `0.6.0-`. For example, on a machine with the server
and the worker:

```bash
sudo pacman -U /var/cache/pacman/pkg/aurcache-server-0.6.0-7-x86_64.pkg.tar.zst /var/cache/pacman/pkg/aurcache-worker-0.6.0-4-x86_64.pkg.tar.zst
```
