---
sidebar_position: 6
---

# Native install (systemd)

AURCache runs on the host without Docker, as two systemd services. This is
often the better choice for the worker: several things the container images do
exist only *because* they are containers, and drop away here.

- `systemd-nspawn` needs a systemd manager, which a container lacks — the image
  ships a wrapper for it. A real host has one.
- pacman 7's Landlock download sandbox needs syscalls that some runtimes block
  or do not implement (older seccomp profiles, qemu emulation), so the images
  set `DisableSandbox` to work everywhere. Natively those syscalls are normally
  available, so it stays on.
- No privileged container, and no qemu/binfmt for the machine's own
  architecture.

## Packages

```bash
paru -S aurcache-server   # the build server and web UI
paru -S aurcache-worker   # a build machine
```

They live in the AUR, not the official repositories, so install them with an
AUR helper (`paru`, `yay`, …).

They are separate because their dependencies are: the server needs no
`devtools`, `base-devel` or `sudo`, and most build machines do not want a
server. Both may be installed together on one host; they share the `aurcache`
user. See [Native packages](./artifacts/native-packages.md) for what the
packages contain and how to build them yourself.

## Server

```bash
$EDITOR /etc/aurcache/server.env
systemctl enable --now aurcache
```

It listens on **8080** (API and web UI), **8081** (the pacman repository) and
**8083** (workers), on every IPv4 interface. Each listener has an address and a
port variable in `server.env`, to keep it to one interface, add IPv6 or move it
off a port something else holds; see [Where the server
listens](../Configuration/environment-variables.md#where-the-server-listens).
State lives in `/var/lib/aurcache`: the repository, the database, the worker CA,
the SSH key for cloning private package sources, and the build logs.

### Build logs

Each build's log is `build_logs/<pkgbase>/<number>.log` under the server's
working directory, overridable with `AURCACHE_BUILD_LOG_PATH` — named after the
build's public identity, the same `<pkgbase>/<number>` the API, the CLI and the
web UI use.

Two things worth knowing:

- **A database backup does not contain build logs.** Back up the log directory
  alongside the database if the logs matter to you.
- **A log whose file is missing is not an error.** The build page shows "no log
  for this build" rather than failing, which is also what you get for a build
  that never produced output.

Every PKGBUILD the server reads is sourced through a sandbox — see [Package
parsing](../Configuration/package-parsing.md). That holds for every install
method, not just this one.

Everything is optional in `server.env`; the defaults work for a single machine.
Two worth setting before anything else reaches it:

- `AURCACHE_TLS_SANS` — the host names workers dial this server by, which its
  worker certificate must be valid for, and `AURCACHE_PUBLIC_URL` — where
  pacman clients fetch the repository.
- The `OAUTH_*` block. With all of them unset there is **no authentication**,
  which is only sensible on a machine nothing else can reach. See
  [Authentication](../Configuration/authentication.md), and note
  `OAUTH_ALLOWED_USERS` if your provider is a public one.

## Worker

```bash
$EDITOR /etc/aurcache/worker.env    # AURCACHE_URL: the server's https://<host>:8083
systemctl enable --now aurcache-worker
```

The worker then waits for approval on the server's **Workers** page. To skip
that, give the worker the secret the server has as `AURCACHE_ENROLLMENT_TOKEN`.
Once approved, it authenticates with its own certificate.

### What the package sets up

Two users, and the split between them is the security model rather than
tidiness:

| | |
|---|---|
| `aurcache` | runs the worker process; owns the mTLS identity and build credentials, and is the only user that can read them |
| `builder` | runs each package build, named explicitly by `makechrootpkg -U`, so a build never inherits the worker's user and cannot reach its secrets by file permissions. What a build may connect to is decided by [the network policy](../workers/split-chroot.md#what-builds-can-reach-on-the-network), which matches the build's cgroup and so holds root's connections inside its container as well |

`builder`'s **primary** group is `aurbuild`. That is load-bearing, not
incidental: `makechrootpkg` carries only the build user's primary uid/gid into
the chroot, so a supplementary group does not exist in there and group-write on
the caches fails from *inside* the chroot, after every host-side check has
already passed.

Directories, with ownership that matters for the same reason:

```
/var/lib/aurcache-worker           aurcache  worker state
/var/lib/aurcache-worker/work      builder   2775, shared to the worker by group
/var/lib/aurcache-worker/chroot    aurcache  the storage pool: its image and mount point
```

Everything that grows -- the base chroot, each build, the source and package
caches -- lives in the storage pool, a btrfs filesystem the worker creates in
`chroot/pool.img` and mounts at `chroot/pool`, with a disk quota per build and
one over the whole worker. A zvol, a partition or a dedicated btrfs filesystem
can back it instead of the image, set with `WORKER_POOL`. On a btrfs root, make
`/var/lib/aurcache-worker/chroot` a subvolume of its own before the first start,
so host snapshots leave the image alone. See [Storage pool](../workers/storage-pool.md).

### Why the worker's unit is not hardened

`aurcache.service` takes the full set of systemd hardening directives.
`aurcache-worker.service` deliberately does not, and the unit says so inline.
Its whole job is `sudo mkarchroot` and `sudo makechrootpkg`, which mount,
unshare and chroot. `NoNewPrivileges=yes` alone stops every build before it
starts; `ProtectSystem=strict` makes the chroot and pacman's cache read-only;
`RestrictNamespaces=yes` forbids what `systemd-nspawn` *is*.

The isolation that matters here is not systemd's. Each build runs in its own
devtools chroot as a different unprivileged user, and the two places a PKGBUILD
is executed *outside* that chroot are confined with Landlock.

### `aurcache-build`, the patched `makechrootpkg`

`makechrootpkg` executes the PKGBUILD twice outside the chroot — once for
`makepkg --verifysource`, once to read `pkgbase`/`pkgname`. A PKGBUILD is bash,
so unconfined either one lets a build write another build's files. Checksums are
no defence: they are declared by the PKGBUILD being run.

The package installs a copy of it as `/usr/lib/aurcache/bin/aurcache-build`
with those two sites wrapped in `aurcache-sandbox`, and the worker names that
path absolutely. The copy also takes a leading `--interface=N` that the stock
script rejects, so the two cannot stand in for each other: the worker checks the
copy at startup and refuses to start without it. It is derived at install time from the `devtools` on **this**
machine rather than shipped pre-patched, because `makechrootpkg` sources six
files from `/usr/share/devtools/lib` and `/usr/share/makepkg/util` at runtime —
a copy taken against one devtools release would end up running against
another's libraries.

A pacman hook re-derives it whenever `devtools` is installed or upgraded. If a
future devtools moves one of those two call sites the hook **fails the
transaction and removes the stale copy**, so the worker refuses to start rather
than quietly building with two steps unconfined. If that happens, please report
it with your `devtools` version.

Nothing is installed into `/usr/local`, and nothing shadows `makechrootpkg` for
other users: running it yourself gets the packaged one.

Those two sites, and the worker's own `makepkg --printsrcinfo` that reads the
dependencies a build installs, may read everything but the paths listed in
`/etc/aurcache/sandbox-protected`, the worker's own secrets. The sandbox reads
that file as the build user, so keep it readable by everyone: it lists paths,
not secrets. A missing file means "protect nothing". So does a symlink to
`/dev/null`, which masks the list. So does a list that the build user cannot
read: a file at `0600 root`, a directory, a socket, a file that is not UTF-8,
a symlink to nothing or a path reached through one, a symlink loop, or a path
through a file. A FIFO, a device or a file larger than 1 MiB that the build
user cannot open counts too. Then the build runs, and its log has a warning
that says what to fix. Builds can then also connect to every UNIX socket, so
the worker stops the agents of
[named SSH keys](../workers/credentials.md#named-keys) when the next build
starts.

A FIFO or a device other than `/dev/null` that the build user can open refuses
every build. So does a file larger than 1 MiB that it can open, or an entry
under a directory that does not exist. Any other error, such as an I/O error
or too many open files, refuses the build too: fix what the error names, then
retry. An entry that is a symlink into a directory that does not exist, or
that the build user cannot look up, is protected where the link is. Its target
is not protected until that directory exists, and the build log has no warning
about it. Create the directory before you put a secret there.
An entry that is `/`, or a path that resolves to it, protects nothing: a build
that can read nothing cannot run. The sandbox ignores it, and the build log
shows a warning. Name the directories to protect instead. List one path per
line. Comments start with `#` at the start of a line or after whitespace, as in
a shell, so a path cannot contain ` #`.

## Both on one machine

Install both packages. They share the `aurcache` user and their state
directories are separate, so no extra configuration is needed — point
`AURCACHE_URL` in `worker.env` at `https://localhost:8083`, which is also its
default. A server moved to another worker port with `AURCACHE_WORKER_PORT`
needs that port in `AURCACHE_URL` too.

## Building the packages yourself

See [Native packages](./artifacts/native-packages.md).
