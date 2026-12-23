---
sidebar_position: 2
---

# Worker Configuration

:::note Upgrading from a single container
If you are still running AURCache as one container, it keeps working through the
[hybrid compatibility image](./hybrid.md).
Everything on this page applies to a worker you run
yourself.
:::


A build worker is a long-lived process that enrolls with AURCache, claims build
jobs, builds each package in its own `devtools` chroot, and uploads the result.
A worker starts from its environment variables. Its policy and tuning settings —
concurrency, build limits, cache budgets, timeouts — can then be set for it from
AURCache, on the worker's own page, and reach it without a restart. Everything
else (its identity, its paths, what a build may reach) stays on the machine.

## Seeing what a worker is running

A worker tells the server which of its settings can be configured, and what each
of them resolved to on that machine. Follow a worker from the **Workers** list to
its own page — `/worker/<name>` — to see both: the value in force, where it came
from, and the variable that set it.

Worker names are not required to be unique: a worker is called whatever its
machine reports (`WORKER_NAME`, or the hostname), and a revoked worker keeps its
row so old builds still name the machine that ran them. Where two workers share
a name the page asks which you meant, and each is also reachable by the
fingerprint that is its real identity.

This is where a value that did not parse shows up. `WORKER_BUILDDIR_MAX_BYTES`
set to something the worker cannot read does not stop it starting — it falls back
and carries on — but the page then says the value was refused and names what is
running instead, and the worker's row is flagged in the list. Before, the only
trace was a line in that machine's journal.

## Setting values from AURCache

Each setting on a worker's page has a field. Change as many as you need, then
**Save**: the whole set is saved as one change, so a worker never picks up half
of it — fewer builds with more memory each cannot arrive as more builds with
more memory each. The CLI does the same:

```bash
aurcli worker config 3                                  # show
aurcli worker config 3 --set concurrency=2 --set build_memory_max=48G
aurcli worker config 3 --reset build_timeout            # back to the worker's own
```

A value is checked against what that worker says it accepts before it is saved,
so `1.5 bananas` for a size is refused where you typed it. The worker picks the
save up on its next heartbeat (every 15 seconds), or when it next checks in if
it is offline, and its page then shows the value as *set here*. When it takes
effect depends on the setting, and the page says which:

| Takes effect | Settings |
|---|---|
| At once | concurrency (running builds finish; nothing new starts over the new limit), priority and package affinity, the `WORKER_TOTAL_BUILD_*` totals |
| From the next build | per-build limits, build timeout, keyserver — builds already running keep what they started with |
| At its next pass | cache budgets and TTLs, build-tree budgets, chroot refresh and poll intervals |

The totals apply to builds already running: lowering the total memory below
what they are using makes the kernel reclaim and then kill one of them.

A worker can still refuse a value AURCache accepted — a CPU limit on a host
whose cgroup cannot take one, say. It then keeps the value it was running (a
refusal never loosens a limit), and the page shows the refusal and why.

Removing a value (**Reset**) returns the setting to the worker's own: its
`_DEFAULT` variable if it has one, otherwise its built-in default. A value set
for a setting the worker no longer offers — renamed or removed in an upgrade —
is kept and listed separately rather than deleted, so you can clear it.

Values set here are included in a backup (**Settings → Backup**), with the
worker they belong to, and restored with it.

### `_DEFAULT`: a value the server may take over

Every setting that page lists reads two variables:

| In the worker's environment | Meaning |
|---|---|
| `WORKER_CONCURRENCY=4` | **Pin.** This machine runs 4, whatever anything else says. |
| `WORKER_CONCURRENCY_DEFAULT=4` | **Default.** This machine runs 4 until a value is set for it on the server. |

A value set in AURCache beats `_DEFAULT` but not the pin: the order is pin, then
AURCache, then `_DEFAULT`, then the built-in default. So a machine can keep a
value out of AURCache's hands — its memory limit, say — while leaving its
concurrency to be managed centrally. A pinned setting's field is disabled, and
the page names the variable doing the pinning.

Renaming a variable is the whole of the handover: `WORKER_CONCURRENCY=2`
becomes `WORKER_CONCURRENCY_DEFAULT=2`, and the machine keeps running 2 until a
value is set for it. The compose files AURCache ships, and those `aurcli
setup` writes, use the `_DEFAULT` names. A worker older than this feature ignores
`_DEFAULT` and runs its built-in default instead, so upgrade workers before
renaming their variables.

Only the settings that page lists read `_DEFAULT`. The ones that decide what a
build can reach — the chroot directory, the bind mounts, the build user — are
deliberately not among them: a worker runs `devtools` as root, so those stay on
the machine, where they always were.

## Identity and capabilities

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_NAME` | String | Name shown on the Workers page | hostname |
| `WORKER_ARCHES` | String | Architectures this worker builds, comma or space separated | host architecture |
| `WORKER_CONCURRENCY` | Integer | Maximum builds at once | 1 |

:::note Raising concurrency
Each build is already parallel — `MAKEFLAGS=-j$(nproc)` is set inside every
build — so `WORKER_CONCURRENCY=N` runs up to N × CPU-count compiler processes,
and each concurrent build additionally holds its own chroot copy and package
cache. Raise it when you have memory and disk headroom, not simply because the
machine has cores; two or three is a large increase for most hosts.
:::

## Building for another architecture

A worker builds in a chroot of its own architecture, so it builds for that
architecture only.

A foreign-architecture worker is the *same* worker image run emulated, with
`platform: linux/arm64` (or `linux/arm/v7`). Docker uses binfmt_misc to register
the qemu interpreter for that platform, so from the worker's point of view it is
building natively and the build path is identical to a native worker's.

The bundled compose file ships this behind a profile:

```bash
docker compose --profile arm up -d
```

which also runs `tonistiigi/binfmt` once to register the handlers on the host
kernel. Emulated builds are slow, so that worker is configured with
`WORKER_CONCURRENCY=1`; if you later add a native aarch64 machine, give it a
higher [priority](./routing.md) and aarch64 jobs will prefer it,
falling back to emulation only when it is busy or offline.

Supported platforms are `x86_64`, `aarch64` and `armv7` — the Arch Linux base
image the worker is built on exists only for those. Emulation itself only runs
one way: qemu user-mode runs on an x86_64 host, so cross builds always start
there.

If a worker fails to start with `exec container process (missing dynamic
library?)`, its qemu/binfmt setup is misconfigured: `binfmt_misc` must be
enabled in the kernel (`cat /proc/sys/fs/binfmt_misc/status`), enabling it with
`mount binfmt_misc -t binfmt_misc /proc/sys/fs/binfmt_misc` if not.

## What runs as root

A build runs as the unprivileged build user (`builder` by default) in a copy
of the base chroot, and cannot become root in it: the build user has no
`sudo` entry in the chroot, and the build's container runs with
`no_new_privs`, so no setuid program or file capability changes who it is.

Everything a build needs installed is installed before it starts, by the
worker, as root in the build's copy. Root also starts the build itself:

| Step | Runs as | Network | Runs code from packages |
|---|---|---|---|
| Sync the package databases, upgrade the system | root | yes | official repositories only; AURCache's repository is left out of the upgrade |
| Download the build's dependencies (`pacman -Sw`) | root | yes | no: nothing is installed |
| Install the build's dependencies (`pacman -S --asdeps`) | root | **none** | yes: their `.install` scriptlets and alpm hooks |
| Start the build (`/chrootbuild` reads `/etc/profile` and runs `sudo`) | root | as configured for builds | yes: whatever the dependencies installed for those, such as an `/etc/profile.d` script or a PAM module |
| The build (`makepkg`) | build user | as configured for builds | yes: the PKGBUILD and its tools |

The dependencies are what makepkg would install: the PKGBUILD's `depends`,
`makedepends` and, unless the build runs with `--nocheck`, `checkdepends`,
including those for the build's architecture; with `--nodeps`, none. The
worker reads them with `makepkg --printsrcinfo`, confined the same way as the
source download, in the build's cgroup and under its limits and timeout. The
build itself still checks them, and fails on anything missing rather than
installing it.

The install runs under `aurcache-sandbox offline`, which applies every
layer it can:

- `no_new_privs`;
- a network namespace of its own, with nothing in it, where root may create
  one (as in the worker's container);
- a seccomp filter: no socket but a UNIX one (IPv4 and IPv6 of every kind,
  packet sockets, netlink and vsock all fail), no io_uring, and no kernel
  keyring, whose `request_key` would have the host resolve a name for it;
- `CAP_NET_RAW`, `CAP_NET_ADMIN`, `CAP_SYS_ADMIN` and `CAP_SYS_PTRACE`
  dropped from every capability set, so root cannot enter another network
  namespace again or take over a process that is in one;
- Landlock where the kernel has it: no TCP (ABI 4, Linux 6.7), no abstract
  UNIX sockets or signals outside the install (ABI 6, Linux 6.12), no
  connecting to a UNIX socket by its path (ABI 9).

The install needs the namespace or the filter; if neither can be applied, it
is refused and the build fails. The build log names the layers that applied,
as in `aurcache-sandbox offline: netns+seccomp+landlock(abi 9)`, and every
process a scriptlet starts inherits all of them. Each of the two alone leaves
something the other covers:

- **The namespace alone**, as on an emulated worker, leaves `AF_VSOCK`, which
  no network namespace confines: on a worker in a virtual machine, a
  scriptlet can reach the hypervisor's vsock services, unless the
  container's own filter refuses them ([below](#vsock)). It would leave the
  kernel keyring too, but the container's own filter refuses that (below),
  and under emulation, where neither filter can be installed, qemu
  implements none of the keyring calls.
- **The filter alone**, where root cannot create a namespace, leaves UNIX
  sockets, and on kernels before 6.12, where Landlock does not scope them,
  the abstract UNIX sockets of the worker's network namespace with them.

Of the build's binds, the sync, the upgrade and the install get only its
package cache, and the install the sandbox as well. Its container also drops
`CAP_MKNOD`: a container kept in the build's cgroup has no device policy, so a
device node made there would open the host's device.

None of this holds root as the build starts: `/chrootbuild` runs there with
the build's network, and runs whatever the dependencies left for it. Only a
network policy matched on the build's cgroup holds it, since nspawn keeps
the container in that cgroup; one matched on the build user does not. What
every container takes away is what would get around such a policy: raw
packets (`CAP_NET_RAW`), a kernel NFS mount, whose sockets are not the
cgroup's, and the kernel keyring. Every container whose root keeps
`CAP_SYS_ADMIN`, which is every one but the build's (and the shell `-x`
opens on a failed build, which reuses the build's arguments), may not mount
at all.
The build's container drops `CAP_SYS_ADMIN`, `CAP_SYS_PTRACE`,
`CAP_SYS_BOOT`, `CAP_SYS_MODULE`, `CAP_SYS_RAWIO`, `CAP_MKNOD`,
`CAP_AUDIT_CONTROL` and `CAP_LINUX_IMMUTABLE`, none of which root needs to
become the build user, so root there cannot mount either. What the build's
container is left is mounting in a user namespace of its own, where the kernel
mounts no NFS and keeps every read-only bind read-only. Once a dependency has
run in the copy, the build script reads none of the copy's configuration as
root, and follows no link in it.

### vsock

No network namespace confines `AF_VSOCK` sockets and no network policy sees
them: on a worker in a virtual machine, a build could reach the hypervisor's
vsock services through one, and any vsock listener in the machine itself
(systemd 256 and later can serve `sshd` on vsock in a guest). So a seccomp
filter refuses them, and io_uring, which can create one without `socket`,
everywhere a PKGBUILD's code runs on the worker:

- every container of a build: the build script starts each one under
  `aurcache-sandbox container`, which installs the filter before
  `systemd-nspawn` starts, whatever nspawn's version;
- the PKGBUILD's runs outside the chroot, under `aurcache-sandbox
  --allow-build-env`;
- the install, whose filter allows no socket but a UNIX one.

Every other family stays open: that is the network policy's to say. 32-bit
glibc programs keep working, but a 32-bit program that creates its sockets
through `socketcall` (a Go `linux/386` binary, some musl and old glibc
builds) gets `ENOSYS` for every socket.

:::note What a build cannot do
No setuid program works in the build, so neither do the setuid helpers some
`check()` steps use: `newuidmap` and `newgidmap` for a user namespace with
more than one user, or `fusermount3` for a FUSE mount. A `check()` that uses
the kernel keyring fails too, and so does one that needs io_uring rather
than falling back when it is missing (`io_uring_setup` fails with
`ENOSYS`). Packages whose tests need these build with `--nocheck`. Mounting
in a user namespace of the build's own does work, so a `check()` that runs
`bwrap` or `unshare -rm` to mount something passes, as long as one user
mapped is enough for it and the host allows unprivileged user namespaces.
Ubuntu does not by default: `kernel.apparmor_restrict_unprivileged_userns=1`
takes a new namespace's capabilities away from a process without
`CAP_SYS_ADMIN`, as root in the build's container is, and
`user.max_user_namespaces=0` refuses one anywhere.
:::

:::note Emulated workers
qemu's user-mode emulation refuses seccomp filters, the sandbox's and
nspawn's alike, so on a worker run emulated (see
[Building for another architecture](#building-for-another-architecture)) the
install falls back to the network namespace alone, with the capabilities
above dropped (`aurcache-sandbox offline: netns`), and no container is
refused mounts by a filter. The install's scriptlets and root in the build's
container lack `CAP_SYS_ADMIN`, so they cannot mount in the container's own
namespace, but both can in a user namespace of their own, where no NFS mount
or writable read-only bind can be made. The other containers, which run no
code but the official packages', may mount anything. The keyring stays
closed there because qemu implements none of its calls.

Nor is `AF_VSOCK` refused on an emulated worker: the sandbox cannot install
its filter, and builds anyway, with a warning in each build's log. In a
virtual machine, run an emulated worker only where there is no vsock device,
or keep the vsock modules from loading.
:::

## Swarm and other runtimes

In Docker Swarm the worker is an ordinary service with the same needs: the
permissions a chroot build requires — `privileged: true`, or `SYS_ADMIN` /
`SYS_PTRACE` with seccomp and AppArmor unconfined — plus a writable tmpfs at
`/run`. Constrain workers to particular nodes with the usual Swarm `placement`
rules, which pairs well with [routing](./routing.md) when a package must be
built on a specific machine.

On Kubernetes, workers are a StatefulSet of privileged pods, one per
architecture, each replica with its own volumes for its identity and its
storage pool. See [Kubernetes](../setup/kubernetes.md).

## Routing

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_PACKAGES` | String | Exact pkgbase names this worker is provisioned for | empty |
| `WORKER_PRIORITY` | Integer | Scheduling preference; higher wins | 0 |

See [Routing builds to specific workers](./routing.md).

## Mirrorlist

By default a worker needs none of this: the server sends the mirrorlist for the
build's architecture with each job, and a worker that gets none uses its image's
own `/etc/pacman.d/mirrorlist`.

Set one of these when this worker's mirrors beat the server's — a worker on
other hardware, or across a slow link from the mirror the server prefers.

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_MIRRORLIST_SERVERS` | String | Semicolon-separated mirror URLs, used instead of the server's | empty |
| `WORKER_MIRRORLIST_FILE` | Path | A ready mirrorlist file inside the container | empty |

`WORKER_MIRRORLIST_SERVERS` wins if both are set. Either one makes the worker
tell the server not to send a mirrorlist at all, so nothing is transferred that
would only be discarded.

See [Mirrorlist](../Configuration/mirrorlist.md) for the server side.

## Build credentials

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_GIT_SSH_KEY` | Path | The default SSH key, offered to every build whose package names no other. When set, no key is generated. A file a build could read is warned of at startup: see [Build credentials](./credentials.md#keep-the-file-from-builds) | generate one |
| `WORKER_GIT_SSH_KEYS` | String | Named SSH keys, `name:path` comma separated, each offered only to the builds whose package's **Build SSH key** names it. The worker refuses to start with one whose file a build could read: see [Build credentials](./credentials.md#keep-the-file-from-builds). Read from the environment only, never set by the server. Takes Linux 7.1 or later (Landlock ABI 9), an `aurcache-sandbox` of at least the version that the worker's package requires, and a sandbox policy the build user can read that lists the agents' directory: where the sandbox, asked as the build user, says it would not keep builds from them, the worker holds none of them | none |
| `WORKER_SSH_KNOWN_HOSTS` | Path | `known_hosts` naming the only hosts to trust when fetching sources. While it does not exist, builds accept a host on first use, with a warning. While it cannot be read, builds fail | accept on first use |
| `WORKER_BIND_MOUNTS` | String | Extra `host:chroot` mounts, comma separated | empty |

See [Build credentials](./credentials.md).

## Caches

Workers keep two caches: downloaded upstream sources (`SRCDEST` — tarballs and
VCS checkouts) and downloaded pacman packages. They are budgeted separately
because they differ enormously in size and in what it costs to refill them: a
few large VCS checkouts sharing one budget would evict every cached package,
leaving each build to re-download its dependencies.

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_CACHE_MAX_SIZE` | Size | **Total** cache budget, split evenly between the two pools | `20G` |
| `WORKER_SRCCACHE_MAX_SIZE` | Size | Source budget; overrides half the total | half of total |
| `WORKER_PKGCACHE_MAX_SIZE` | Size | Package budget; overrides half the total | half of total |
| `WORKER_CACHE_TTL` | Duration | Evict sources unused for this long (`0` disables) | `30d` |
| `WORKER_PKGCACHE_TTL` | Duration | Evict packages older than this (`0` disables) | `0` |
| `WORKER_BUILDDIR_MAX_BYTES` | Size | Budget for kept build trees, for packages with a persistent build directory, across every platform; checked before every build | `200G` |
| `WORKER_BUILDDIR_MIN_FREE` | Size | Free space to keep in the storage pool when deciding whether to drop kept build trees; checked before every build | `50G` |

The caches live in the worker's [storage pool](./storage-pool.md),
in a `cache` subvolume beside the chroots, so they count against
`WORKER_DISK_MAX` together with the base chroot and the running builds. Each
package's sources and each kept build tree is a subvolume of its own: its size
is read from btrfs rather than by walking it, and evicting it is instant
however many files it holds. A build is given only its own kept tree. The
budgets here are what eviction keeps them to between builds; leave room under
`WORKER_DISK_MAX` for at least one build's `WORKER_BUILD_DISK_MAX` on top of
them, or a build may find the pool full before its own quota is reached.

Sizes are read the way coreutils reads them: a plain number is bytes, a bare
unit or an `iB` unit is binary, and a `B` unit is decimal -- `450G` and
`450GiB` are both 450&nbsp;GiB, while `450GB` is 450&nbsp;×&nbsp;10⁹ bytes.
Units run from `K` to `T`, in any case, with or without a space before them.
Setting a budget to `0` disables size-based eviction for that pool.

A value the worker cannot read, here or in any other setting, is logged as a
warning at startup and replaced by the default -- check the log after
changing one.

Setting both per-pool budgets makes the split ratio configurable without a
separate knob for it. A pinned pool always wins: the total is a default for
whatever is left unset, not a cap enforced over values you wrote down.

**Package TTL defaults to off** deliberately. A cached package's timestamp is
when it was *downloaded*, not when it was last used — pacman does not touch it
on a cache hit — so age-evicting would discard a package used in every build
simply for being old. Size pressure is the honest bound for that pool.

## Resource limits

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_BUILD_MEMORY_MAX` | Size | Memory each build may use; past it, the kernel kills processes in the build | unlimited |
| `WORKER_BUILD_SWAP_MAX` | Size | Swap each build may use besides that memory | `0` when `WORKER_BUILD_MEMORY_MAX` is set, otherwise unlimited |
| `WORKER_BUILD_CPUS` | Number | CPU time each build may use, in cores; fractions such as `2.5` are allowed | unlimited |
| `WORKER_TOTAL_BUILD_MEMORY_MAX` | Size | Memory all of this worker's builds may use together | unlimited |
| `WORKER_TOTAL_BUILD_SWAP_MAX` | Size | Swap all builds may use together besides that memory | `0` when `WORKER_TOTAL_BUILD_MEMORY_MAX` is set, otherwise unlimited |
| `WORKER_TOTAL_BUILD_CPUS` | Number | CPU time all builds may use together, in cores | unlimited |

The `WORKER_BUILD_*` limits apply to **each build**, so a worker running
`WORKER_CONCURRENCY` builds can use that many times as much. The
`WORKER_TOTAL_BUILD_*` limits bound what the builds use **between them**. The two
nest, and can be combined: with `WORKER_BUILD_MEMORY_MAX=32G` and
`WORKER_TOTAL_BUILD_MEMORY_MAX=48G`, no single build gets more than 32G, and two
running at once share 48G.

A total does not limit how many builds start -- `WORKER_CONCURRENCY` does. Two
builds that each need 30G under a 48G total both start, and the one that
allocates past the total is killed. A build can therefore be killed while under
its own limit; its failure reason says which limit was reached:

| Reason names | What was reached |
|---|---|
| `WORKER_BUILD_MEMORY_MAX` | the build's own limit |
| `WORKER_TOTAL_BUILD_MEMORY_MAX` | the total, shared with the builds running beside it |
| neither | a limit outside the worker: the machine's memory, or one on what runs the worker |

Neither limit includes the worker process itself, which sits beside the builds
rather than under the total, so reaching the total can only ever stop a build.
To bound literally everything, limit what runs the worker instead:
`MemoryMax=`/`CPUQuota=` on the systemd unit, `--memory`/`--cpus` on its
container. The totals are applied when the worker starts; changing one takes a
restart.

**A memory limit limits swap too.** On its own, a cgroup's memory limit only
bounds RAM: a build over it is pushed out to swap rather than stopped, which on
a machine with swap means no limit at all. So setting `WORKER_BUILD_MEMORY_MAX`
also sets the build's swap allowance to zero, and a build that needs more is
killed. Set `WORKER_BUILD_SWAP_MAX` to allow some. The total works the same way,
with `WORKER_TOTAL_BUILD_SWAP_MAX`. A build killed this way fails
with a reason that names the limit, rather than a bare exit code.

**A CPU limit also limits parallelism.** `nproc` inside the build still counts
every core, so the worker lowers `MAKEFLAGS`, `OMP_NUM_THREADS` and
`CARGO_BUILD_JOBS` to the number of CPUs allowed -- the smaller of
`WORKER_BUILD_CPUS` and `WORKER_TOTAL_BUILD_CPUS` when both are set. Without that, a build limited
to 6 CPUs on a 24-core machine would start 24 compilers, each holding its own
memory. A build that picks its parallelism some other way is still held to the
limit, only less efficiently.

The limits are enforced with cgroups -- each build's own, under a `builds`
cgroup that holds the total -- which need the same thing the build's memory
figure does: a privileged container, or `Delegate=yes` on the systemd unit (the
packaged unit has it). The host must use cgroup v2. Limits are best effort. A
worker that cannot enforce a limit runs builds without it, and keeps the
limits that it can enforce: a worker whose `cpu` controller cannot be enabled
still applies the memory limits, and a memory limit whose swap limit cannot be
written still caps the RAM. The worker says at startup which limits apply. It
adds a line to the log of each build that runs without one of its limits or
without a total, with the limit, the fix and a link here.

When AURCache sends a limit that the worker cannot enforce at that time, the
worker refuses it, and the previous value stands. This is any limit on a
worker without a cgroup per build, a CPU limit where the `cpu` controller
cannot be enabled, and a changed total that does not apply. A build's own
limit can also fail only when the build starts. That build then runs without
it, and its log says so.

The [Docker worker](./docker.md) keeps its own `CPU_LIMIT` (milli-CPUs) and
`MEMORY_LIMIT` (MB, negative for unlimited). Like the settings above, they are
listed on the worker's page and can be set there, and read `CPU_LIMIT_DEFAULT`
and `MEMORY_LIMIT_DEFAULT` as defaults AURCache may override; the plain names
still pin. Its builder image and build directory are not settable from
AURCache.

## Locations

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_DATA_DIR` | Path | Worker identity, credentials, chroots | `/var/lib/aurcache-worker` |
| `WORKER_CHROOT_DIR` | Path | Where the storage pool's image and mount point go (see below) | `<data dir>/chroot` |
| `WORKER_CHROOT_REFRESH_INTERVAL` | Duration | How long a `pacman -Syu`'d base chroot counts as current (`0` refreshes before every build) | `15m` |
| `WORKER_BUILD_USER` | String | The user each build runs as. Its primary group must be `aurbuild`: `makechrootpkg` carries only the primary group into the chroot | `builder` |

The base chroot is brought up to date with `pacman -Syu` before a build, but
not more often than `WORKER_CHROOT_REFRESH_INTERVAL`. The refresh takes around
13 seconds, so paying it per build delayed every build start in a burst; measured over a day on one
worker, 23 of 26 refreshes upgraded nothing at all, because Arch's repositories
move a few times a day rather than a few times an hour. Lower it if you would
rather have the newest dependencies than the fastest starts; `0` refreshes
before every build.

Each build then brings its own copy of the base up to date: it syncs every
repository, AURCache's included, upgrades from the official ones alone -- or
those the `pacman_conf` setting lists -- and installs its dependencies, which
may come from AURCache. The base chroot's own refresh never sees AURCache's
repository either. pacman acts on `replaces=` only during an upgrade, and an
upgrade that saw the repository would swap a package built there in for any
installed package it names that the official repositories no longer carry --
one dropped from them since the base was made -- in every build that
followed.

`WORKER_DATA_DIR` **must be a persisted volume.** It holds the worker's identity
and its generated SSH key; if it is lost, the worker re-enrolls as a new,
unapproved worker and generates a new key, which the remote will no longer
accept.

## Disk quota and the storage pool

The pool's own variables (`WORKER_POOL`, `WORKER_DISK_MAX`,
`WORKER_BUILD_DISK_MAX`, `WORKER_DISK_RESERVE`, `WORKER_CHROOT_DIR`) are listed
in [Storage pool](./storage-pool.md).

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_KEEP_FAILED` | Duration | How long a failed build's chroot is kept for inspection | unset (keeps nothing) |

Every chroot, build and cache lives in the worker's **storage pool**, a btrfs
filesystem with quotas. The kernel enforces both limits as builds write: a
build that tries to fill the disk fails with "Disk quota exceeded" and nothing
outside the pool is touched. By default the pool is a sparse image file that
needs no setup. On ZFS, a zvol is better.

[Storage pool](./storage-pool.md) covers the three backings (an image file, a
zvol or partition, a dedicated btrfs filesystem), their tuning, sizing, and
resizing.

When `WORKER_KEEP_FAILED` is set, a failed build's chroot is kept at
`<pool>/kept-<id>` (with its workdir beside it, and its build tree at
`<pool>/kept-<id>.build` when the build kept one) instead of deleted, so a
failure can be inspected in the state it died in. The build's page says where
and until when, and shows the one `systemd-nspawn` command that enters it.
Canceled, timed-out and out-of-disk builds are never kept, and one-shot
builds neither; a kept build counts against `WORKER_DISK_MAX` and is deleted
early, oldest first, when the pool needs the room.

## Timing

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_BUILD_TIMEOUT` | Duration | Kill a build after this long (`0` disables), or after the package's job timeout when that is shorter | `3h` |
| `WORKER_POLL_INTERVAL` | Duration | Time between job claims when idle | `10s` |
| `WORKER_KEYSERVER` | String | Keyserver for `validpgpkeys` | `hkps://keyserver.ubuntu.com` |

Durations are a plain number of seconds, or terms with a unit that add up:
`90s`, `15m`, `3h`, `1h30m`, `2h 30min`, `30d`, `2w`. Units are `s`, `m` (minutes),
`h`, `d` and `w`, or spelled out (`min`, `hours`, `days`), in any case. Like
sizes, a value that cannot be read is logged at startup and the default used.

A build stops at the shorter of `WORKER_BUILD_TIMEOUT` and its package's job
timeout (`JOB_TIMEOUT`, an hour by default, which a package can set for itself),
and its log says which it ran into. Very large packages need both raised: an
hour, or three, is generous for ordinary packages and nowhere near enough for
something like a browser or a game engine. Raising the package's own job
timeout leaves every other package's as it is.

## Connecting to AURCache

| Variable | Type | Description | Default |
|---|---|---|---|
| `AURCACHE_URL` | String | Worker protocol endpoint (HTTPS + mTLS) | `https://localhost:8083` |
| `AURCACHE_SERVER_CA_FINGERPRINT` | String | Pin the server's CA (SHA-256 hex) | trust on first use |
| `AURCACHE_ENROLLMENT_DIR` | Path | Shared volume for zero-touch approval | `/enroll` |
| `AURCACHE_ENROLLMENT_TOKEN` | String | Shared secret for non-interactive approval | none |
| `AURCACHE_REPO_URL` | String | The package repository's base URL as this worker reaches it, in place of the one the server gives every worker | the server's |
| `AURCACHE_REPO_HOST` | String | Only the host of that URL, for a worker that reaches the repository at another address | the server's |

The server renders one repository URL for every worker from its
`AURCACHE_PUBLIC_URL`. A worker that reaches the repository another way — inside
the compose network rather than through a reverse proxy, say — sets one of the
last two.

## What builds can reach on the network

A build runs in the worker's network namespace -- `systemd-nspawn` gives it no
network of its own -- and it runs code from people other than you: the
PKGBUILD, as the build user, and whatever its dependencies left for root to
run as the build starts (see [What runs as root](#what-runs-as-root)). Two
kinds of destination must stay out of its reach:

- **the server**. Its worker protocol (`8083`) accepts a registration from
  anyone, one mistaken approval away from a worker certificate; its web UI and
  API (`8080`) serve anyone who reaches them when
  [OAuth](../Configuration/authentication.md) is not configured, so a build
  could add, delete and patch packages and change settings;
- **the worker's local network**: routers, NAS admin pages, databases, and
  whatever listens on the worker's own machine.

So the worker puts a network policy on every build, in an `nftables` table of
its own, `inet aurcache_worker_<id>`, named after the worker's fingerprint so
that workers sharing a network namespace each keep theirs. For each
connection a build makes, in this order:

1. DNS is allowed to the resolvers in the worker's `/etc/resolv.conf`, and to
   the stub resolver of a systemd-resolved that runs beside the worker. If
   that file names no resolver, DNS to `127.0.0.1` is allowed.
2. **The allowlist is allowed**, exact `host:port` pairs: the hosts named by
   the `Server =` lines of the build's `pacman.conf` (AURCache's repository, a
   LAN mirror, the mirrorlist that AURCache sends), and `WORKER_BUILD_ALLOW`.
3. **Local destinations are refused**, unless the package's builds may reach
   the local network (see
   [below](#packages-that-may-reach-the-local-network)):
   - loopback, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`,
     `169.254.0.0/16`, `100.64.0.0/10`, `240.0.0.0/4`, `fc00::/7`,
     `fe80::/10` and multicast;
   - every address of the worker's own machine, its public ones included;
   - the worker's links: the prefix of every address on its interfaces,
     however it got there (DHCP, `noprefixroute`, a VRF), and the peer of a
     point-to-point link. A LAN on public IPv4 addresses, or the global IPv6
     addresses of a dual-stack one, is local by this rule;
   - every address of the server's hosts -- the repository's, and the one in
     the worker's `AURCACHE_URL` -- wherever they are: on your LAN, on another
     VLAN of a routed network, or on the internet. Past the repository
     itself, which 2. allows, those hosts' other ports -- the server's worker
     protocol and API among them -- are refused. A server behind a CDN or a
     proxy address shared with other sites has the other ports of that
     address refused too.

   The exception is a listener of the same build: a test suite that starts a
   server on `127.0.0.1` and connects to it still passes.
4. Everything else -- the AUR, source hosts, the official mirrors, the rest of
   the internet -- is allowed.

So on the server's hosts, and anywhere on your network, the worker protocol and
the web UI and API are refused on whatever port they are published, along with
everything else on that machine but the repository. Another service there -- a
GitLab beside AURCache on the same NAS, say -- is opened by allowing exactly its
`host:port`: `truenas.lan:30080` opens that port and no other, to TCP and UDP
alike. An entry opens an address and port, not a name: everything served there
is reachable through it, every virtual host of a reverse proxy on that port
included. That holds for the repository too, so an API behind the same proxy and
port as the repository is reachable (see below).

A refusal is a TCP reset or an ICMP error, so the build fails at once rather
than timing out, and the build's log ends with the destinations it was
refused and why. When something other than loopback was refused, the log
also says how to let the package's builds reach the local network:

```text
[worker] the build network policy refused connections to:
[worker]   192.168.1.20:3632/tcp: a local address; if the build needs it, the worker's WORKER_BUILD_ALLOW can allow it (host:port)
[worker] this package's builds may not reach the local network. A package that tries to may be probing your network. Only for a package that you trust, such as one from your own repository, set its build_local_network setting to on: on the package's page in AURCache, under Build config, or with `aurcli raw PATCH /package/hello/settings/build_local_network --body '{"value": "on"}'`
```

A build that may reach the local network says so at its start:

```text
[worker] network: this build may reach the local network (the package's build_local_network setting)
```

Names are resolved, and the worker's links read, when each build starts, so
a host whose address changed, or a prefix that the network added, is picked up
by the next build without a restart. A destination beyond a router -- the
internet, through the default route -- is on none of those prefixes, and stays
reachable. A name in the allowlist that does not resolve is left out, and the
build's log says so. The server's hosts -- the repository's, and the one in
`AURCACHE_URL` -- are resolved, and the worker's links read, at startup too.
If either fails, builds run without the policy, and the worker tries again
every ten minutes while no build runs (see
[below](#when-the-policy-cannot-be-applied)).
Builds only add to what they make local, so an address that the server's
hosts no longer have, or a prefix that the worker no longer has, stays
refused until the worker restarts.

The rules match the build's cgroup, which holds everything the build runs,
root in its containers included, from before the first of it starts; the
worker's own connections to the server are not affected. The
[design](https://github.com/Lukas-Heiligenbrunner/AURCache/blob/master/design/implemented/build-network.md#root-in-the-builds-container)
says how the build's containers rule out what a match on connections cannot
see: raw frames, and connections that the kernel opens for root.

Workers of one server can share a network namespace, as containers on the
host's network or as units on one machine: each keeps a table of its own.
Workers of different servers need network namespaces of their own: their
builds can have the same id, and each would refuse the other's build its own
listeners. With `WORKER_BUILD_FIREWALL=0` a worker removes its table, so no
earlier run's rules hold its builds.

Where the worker cannot apply the policy, builds run without it, with the
server and your network open to them. The worker says so in its log, and in
the log of each build that runs without it, with how to fix the cause. Its
page in AURCache shows the warning once a build runs without the policy (see
[When the policy cannot be applied](#when-the-policy-cannot-be-applied)).
With `WORKER_BUILD_FIREWALL=required`, such a worker takes no builds instead:
it stays online but claims none, so they go to other workers, and its log
says why at startup and every ten minutes.

There is no fallback that matches the build user instead: it would leave out
root in the build's container, which is where code left by a dependency runs.
Setting `WORKER_BUILD_FIREWALL=0` builds without the policy on purpose. The
worker then warns once at startup, with how to turn the policy on, and the
build logs and the worker's page say nothing.

A native worker upgraded from a release that firewalled builds with
`iptables` keeps that release's rule, which refuses the build user the
worker-protocol port, until the machine reboots. It refuses nothing the policy
allows; `iptables -S OUTPUT` (and `ip6tables -S OUTPUT`) show it, and
`iptables -D` with the same arguments removes it.

| Variable | Type | Description | Default |
|---|---|---|---|
| `WORKER_BUILD_ALLOW` | List | Local destinations that every build on this worker may reach, TCP and UDP, as `host:port` separated by commas (an IPv6 address in brackets: `[fd00::5]:3632`; a link-local one with a zone, `[fe80::1%eth0]:22`, is refused) | none |
| `WORKER_BUILD_FIREWALL` | Mode | `0` (or `false`, `no`, `off`) puts no network policy on builds. `auto` (or `1`, `true`, `yes`, `on`) applies it where the worker can, and elsewhere builds run without it, with a warning. `required` applies it, and where the worker cannot, the worker takes no builds. Any other value reads as `auto`, with a warning that lists the values above | `auto` |

Both are this machine's alone; AURCache cannot set them.

What the policy does not cover:

- **An API on the same address and port as the repository.** Behind one
  reverse proxy serving both at `https://aurcache.example.com`, or each at a
  name of its own on the same address and port, a build reaches the API
  through the proxy wherever it reaches the repository.
  Configure OAuth, serve the repository on an address or port of its own, or
  have the proxy refuse the API to the workers' addresses: a worker itself
  only ever uses the worker protocol.
- **The worker protocol on the repository's address and port**, such as one
  TLS passthrough on 443 serving both: the repository is allowed, so the
  worker protocol is reached through it. Give the worker protocol a port of
  its own.
- **An API on an address of its own**, away from the server's hosts and from
  your network, such as an API published on the internet at another address
  than the repository and the worker protocol: a build reaches it as anyone on
  the internet does, so it needs OAuth. A firewall that admits only
  the workers' addresses to it does not tell builds from workers, since builds
  connect from those same addresses.
- **Anything else on a public address**: only local addresses, the
  worker's links and the server's hosts are refused.
- **A destination reached through a route you added**, a VPN's or a static
  one, unless it is local otherwise: the worker's links are the prefixes of
  its own addresses, and a tunnel that carries the internet is routed the
  same way as one that carries a LAN.
- **A containerised worker on a bridge network**: its links are the
  container's own, so the host's LAN counts as local only through the fixed
  ranges.
- **A LAN wider than the worker's address**: on a DHCPv6-only network the
  host's address is a /128, so the LAN's /64 is not refused, and neither is a
  default gateway outside every address prefix.
- **`AF_VSOCK`**: no network namespace confines it and nftables cannot filter
  it, so where nothing else refuses it, a build on a worker in a virtual
  machine can reach the hypervisor's vsock services and vsock listeners in the
  machine itself. [What runs as root](#what-runs-as-root) says where the
  sandbox refuses it.
- **A NAT64 translator** translates to whatever IPv4 address a build names,
  local ones included, unless it refuses them itself.
- **`flush ruleset`**, which many nftables configurations start with, removes
  the worker's table: running builds go unrestricted, and the next builds run
  without the policy, with the warning, until you restart the worker. With
  `WORKER_BUILD_FIREWALL=required`, the next build fails instead, and the
  worker takes no more builds until you restart it.

If one package needs your network, set its `build_local_network` to `on`
(see [above](#packages-that-may-reach-the-local-network)). If every build of
a worker needs one [distcc](https://www.distcc.org/) helper, a git server or a
cache on your network, add it to `WORKER_BUILD_ALLOW`. A distccd that builds
reach runs any build's compilers, so make its helpers dedicated machines, with
`--allow` set to the workers.

The [Docker worker](./docker.md#what-builds-can-reach-on-the-network) has no
such policy yet.

### Packages that may reach the local network

A package's `build_local_network` setting lets its builds past rule 3: they
may then reach every destination except loopback and the server's worker
protocol. That includes the private ranges, your LAN, the worker's own
addresses, and the server's hosts on every port except the worker protocol's.
On loopback, a build still reaches only its own listeners. The worker
protocol is refused at the addresses and the port that the worker connects
to. If the repository shares that address and port, as with one TLS
passthrough on 443, both stay reachable. The setting takes three values:

- `auto`, the default: builds may reach the local network when the package
  comes from a git repository on the local network. AURCache decides when it
  adds the package and again at each version check: a `file://` URL or a
  local path, a local address, or a host name with a local address (a
  private, link-local, `100.64.0.0/10` or unique local IPv6 address) and no
  public IPv4 address is on the local network. So is a host name that
  resolves only to loopback. AUR packages, uploads and packages from public
  git hosts are not. A global IPv6 address does not make a host public, so
  a LAN host with one stays local. The package's page shows what `auto`
  decided, beside the setting.
- `on`: every build of the package may reach the local network.
- `off`: no build of the package may.

The reason is who writes the PKGBUILD. A package from your own git server is
yours, and often fetches its sources from that same server. An AUR package is
the one that may know your network and try to reach a service there that has
no authentication (Ollama, the Docker API, Prometheus).

Set it for one package on the package's page in AURCache, under **Build
config**, or for every package on the **Settings** page, under **Builds**.
`BUILD_LOCAL_NETWORK` on the server takes the place of the **Settings** page's
value, and a package's own value still overrides it. With `aurcli`:

```bash
aurcli raw PATCH /package/<pkgbase>/settings/build_local_network --body '{"value": "on"}'
aurcli raw PATCH /settings/build_local_network --body '{"value": "off"}'
```

A worker older than the setting ignores it. A server older than 0.7.0 sends
nothing, and the worker then lets every build reach the local network except
loopback and the worker protocol, as 0.6.0 did. The worker logs a warning the first time that this
occurs. Upgrade the server to keep builds off the local network.
`WORKER_BUILD_ALLOW` stays the way to open one exact `host:port` to every
build of a worker.

What this does not cover:

- With `auto`, whoever controls the DNS of the package's git host decides.
  A host whose owner answers only local addresses at the moment that
  AURCache checks (DNS rebinding) counts as local. Use `auto` only with git
  hosts whose DNS you trust, or set `off` for packages from other hosts.
- With `auto`, a git host that is reachable only over public IPv6 and also
  publishes a private IPv4 address counts as local.
- A build that may reach the local network also reaches what other builds of
  the same worker listen on at the worker host's addresses, except loopback.
- A local mirror of AUR or GitHub repositories, such as a Gitea or Forgejo
  pull mirror, counts as local, so its packages may reach the local network.
  Set `off` for mirrored packages.
- A build that may reach the local network reaches the server's hosts on
  every port except the worker protocol's, AURCache's HTTP API included.
  Without
  [authentication](../Configuration/authentication.md), the API asks for no
  token, so code that such a build runs can change settings, for example
  turn `build_local_network` on for every package. Configure authentication
  to prevent this.
- A git host on your LAN that AURCache resolves only to public addresses
  counts as remote. Examples are a LAN with only global IPv6 addresses, or a
  NAS name with a public A record and hairpin NAT. Its builds may not reach
  the local network until you set `on`. The build log tells you when a build
  is refused a local destination.
- With `auto`, AUR packages and git packages from public hosts never reach
  the local network. Their builds did with 0.6.0. After an upgrade from
  0.6.0, such a build that fetches from your LAN fails until you set `on`.
  The build log says so.
- A git server on your LAN that redirects to a public host still counts as
  local: AURCache decides from the host in the package's URL.
- A build of a package that may reach the local network also runs code from
  its AUR dependencies: a `makedepends` program, or a file that a dependency
  installs, such as one in `/etc/profile.d`. That code reaches the local
  network too.

### When the policy cannot be applied

A worker that cannot apply the policy logs a warning, and adds a line to the
log of each build that runs without it. Its page in AURCache shows the warning
once a build runs without the policy, not when the worker starts:

```text
[worker] network: this build runs without the build network policy. There is no cgroup per build to match builds by. Run the worker's container with `privileged: true`, or set `Delegate=yes` on a native worker's unit. The host must use cgroup v2. See https://lukas-heiligenbrunner.github.io/AURCache/docs/workers/split-chroot#when-the-policy-cannot-be-applied
```

The warning names one of these causes. Fix it, then restart the worker,
unless the table says that the worker tries again by itself.

| Cause | Fix |
|---|---|
| There is no cgroup per build | Run the worker's container with `privileged: true`, or set `Delegate=yes` on a native worker's unit. The host must use cgroup v2. |
| nftables cannot name the builds' cgroup (its path has a `"` or a line break) | Run the worker in a cgroup whose path has neither, such as the unit that the package installs. |
| `sudo` cannot run | Install sudo (the `sudo` package) on the worker. A native worker also needs the package's sudoers rule. |
| `sudo nft` cannot run | Install nftables (the `nftables` package) on the worker. |
| The kernel gives `nft` no nftables (`Protocol not supported`), as under qemu user-mode emulation | Run a worker of the build's own architecture instead of a worker under qemu emulation, on a kernel with nftables. See [Building for another architecture](#building-for-another-architecture). |
| `nft` may not change the ruleset | Run the worker's container with `privileged: true`. A native worker needs the package's sudoers rule. |
| `sudo` cannot become root: the kernel ignores its setuid bit (`"no new privileges" flag is set`, or the `nosuid` option) | Remove `NoNewPrivileges=` from the worker's unit, and the directives that imply it for a service that is not root, such as `SystemCallFilter=`. Remove `no-new-privileges` from the `security_opt` of the worker's container. Mount the filesystem that holds `sudo` without `nosuid`. |
| nftables refused a rule on the builds' cgroup (`socket cgroupv2`) | Run Linux 5.13 or later and nftables 1.0.0 or later, with the kernel modules `nft_socket`, `nft_fib_inet` and `nft_reject_inet` available. |
| A process in the builds' cgroup reached an address that the policy refuses | The kernel cannot match a build from the worker container's own cgroup namespace. Add `cgroup: host` to the worker's compose service (`--cgroupns=host` with `docker run`), as the compose files here do, or run Linux 6.11 or later, or a stable kernel with the fix (6.6.53 or later on 6.6). A Kubernetes pod cannot leave its cgroup namespace, so there the kernel must have the fix. |
| The worker could not check that the policy holds a build's processes | Run the worker's container with `privileged: true` and `cgroup: host` (`--cgroupns=host` with `docker run`). Run a native worker as the unit that the package installs, which sets `Delegate=yes`. |
| A host of the server does not resolve | Make sure that the worker can resolve the hosts in `AURCACHE_URL` and in the repository's address. The worker tries again every ten minutes while no build runs. |
| The worker cannot read the addresses of its interfaces | The worker tries again every ten minutes while no build runs. If this stays, restart the worker. |
| The worker's table is gone (something removed it, as `flush ruleset` does) | Keep other firewalls from removing the worker's table (a `flush ruleset` in their configuration does), then restart the worker. |

A build whose rules do not load into a table that is there fails, and the
next build gets its rules as usual. Only a table that is gone has the worker
run builds without the policy.

A worker that cannot apply the policy removes its table, so that the table
holds no build without that build's own rules. If it cannot remove the
table, it takes no builds, as the table would refuse them their repository.
Its log then says that it could not remove its table `inet
aurcache_worker_<id>`. Remove the table as root (`nft delete table inet
aurcache_worker_<id>`), then restart the worker.

The
[design](https://github.com/Lukas-Heiligenbrunner/AURCache/blob/master/design/implemented/build-network.md#where-builds-cannot-be-matched-by-cgroup)
says why the cgroup namespace matters, and what `cgroup: host` costs.

To have a worker take no builds rather than run them without the policy, set
`WORKER_BUILD_FIREWALL=required`.

## Server-side settings

These are set on the AURCache server, not the worker.

| Variable | Type | Description | Default |
|---|---|---|---|
| `AURCACHE_WORKER_PORT` | Integer | Port for the worker protocol listener | 8083 |
| `AURCACHE_WORKER_IMAGE` | String | Worker image named in the copy-and-run command the **Workers** page shows when no worker exists yet | `ghcr.io/lukas-heiligenbrunner/aurcache-worker:latest` |
| `WORKER_SPILL_DELAY` | Duration | How long before priority stops holding a job back | `60s` |
| `WORKER_LIVENESS_TIMEOUT` | Duration | How long before a quiet worker stops counting as available | `60s` |
| `MAX_ATTEMPTS` | Integer | Requeues before a build is failed for good | 3 |
| `WORKER_CERT_VALIDITY_DAYS` | Integer | Lifetime of an issued worker certificate | 3650 |

Set `AURCACHE_WORKER_IMAGE` when you publish the worker image to your own
registry or want the suggested command to pin a tag — it only changes what that
one command displays, nothing about how workers connect.

Worker certificates are long-lived on purpose. A certificate grants nothing on
its own — authorization is the worker's approval status, which an operator can
revoke at any moment — so a short lifetime would add no security and would
eventually break a worker with no renewal path.
