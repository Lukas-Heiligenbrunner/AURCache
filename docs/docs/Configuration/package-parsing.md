---
sidebar_position: 5
---

# Package parsing

Reading a PKGBUILD means *sourcing* it, so every package the server inspects
runs bash in a process that holds the database credentials and owns the
repository. The server never runs `alpm-pkgbuild-bridge` directly: it runs it
through `aurcache-sandbox`, naming both by absolute path, and refuses to parse
at all if that binary is missing. Nothing depends on `PATH`, so nothing about
the environment can quietly unconfine a parse. This holds for every install
method — the server image carries the same sandbox.

A parse:

- reads its PKGBUILD, and cannot read the server's state: the database, the
  worker CA, build logs, the source cache (other packages' checkouts, private
  ones included), `/etc/aurcache`, where `server.env` keeps the database
  password and the OAuth secret, or a signing key file and passphrase file
  that the operator supplies;
- cannot write the server's files;
- cannot signal or inspect the processes around it;
- sees none of the server's environment;
- cannot reach the Docker socket;
- cannot open a vsock (`AF_VSOCK`) socket, which no network namespace
  confines and no firewall sees: on a server in a virtual machine, one would
  reach the hypervisor's vsock services and the machine's own vsock
  listeners. Nor can it use io_uring, which can open one without the `socket`
  call. This holds with `parse_network` too.

How that is enforced depends on the install, and only the sandbox knows:

- **In the container images** the server runs as root, and each parse runs as
  a separate user, `aurcache-parse`, so ordinary permissions do the work on
  any kernel. The server's state directories must be closed to other users and
  not owned by `aurcache-parse`; the images set this at every start, and the
  sandbox checks it before every parse, refusing with the directory and its
  mode if one is not. A signing key file that `AURCACHE_SIGNING_KEY_FILE`
  supplies and the file that `AURCACHE_SIGNING_KEY_PASSPHRASE_FILE` names are
  private too. The images do not change their modes, and the sandbox refuses
  every parse while one is open to other users. Keep them `0600` or `0400`.
  Where the kernel has Landlock (check
  `/sys/kernel/security/lsm`), it is layered on top: the parse then writes
  nothing at all and cannot open a TCP connection.
- **A native install** runs the server unprivileged, so Landlock is all there
  is: it needs Linux 6.12 or newer with Landlock enabled, and the server
  refuses to parse otherwise.

Either way, vsock and io_uring are refused by a seccomp filter, installed
last. A server run emulated (an image for another architecture, through
qemu) cannot install one, and parses with vsock open: the sandbox warns on
each parse's stderr, which the server shows only when a parse fails, so
nothing in the server's log says so. In a virtual machine with a vsock
device, run the image built for the machine's own architecture.

Denying TCP is hardening rather than a boundary: Landlock covers TCP only, and
only from Linux 6.7, so on Synology, whose kernels predate Landlock, a parse
can connect out. It is there because a parse has no reason to connect
anywhere, and it finds nothing worth sending: no secrets in its environment,
no credentials it can read. If a package could be added that you would mind
phoning home, a host firewall is the control that stops it.

## When a package needs the network to parse

About one AUR package in five hundred computes its version while being sourced,
with `pkgver=$(curl -s https://api.github.com/…)` or `git ls-remote`. Denied the
connection, `pkgver` comes out empty and the parse fails on the missing version
rather than on the connection — so the error says which command wanted the
network and names the setting below.

`parse_network` (or `PARSE_NETWORK=true`) lifts the TCP denial for parsing.
Everything else stays: the parse still cannot read or write the server's
state, still gets no secrets in its environment, and is still isolated from the
processes around it. It is a global setting today,
so turn it on only if you would run those packages' `pkgver` command yourself.
Set it on the Settings page, or in the environment; a value set in the
environment overrides the Settings page, which then shows the setting locked.
A change on the Settings page needs no restart: the next parse of a source that
failed, a retried add included, uses the new value. A source that did parse,
with a wrong version for want of the network for instance, is not parsed again
when the setting changes, only once its commit moves or the server restarts.

The container images ship `curl` but not `git`, so they cannot parse a PKGBUILD
that runs `git ls-remote` while being sourced. An unpatched source that ships a
`.SRCINFO` is not affected, since the server reads that instead. A native
install uses whatever the host has.

## More directories to protect {#protected-directories}

`AURCACHE_PROTECTED_DIR` names further directories to keep unreadable
(colon-separated). It adds to what the list at the top of this page keeps
unreadable rather than replacing it. In the container images these must be
closed to other users too. An entry that is `/`, or a path that resolves to it,
protects nothing: a parse that can read nothing cannot run. The server ignores
it and logs a warning. List the directories to protect instead. Don't put an
inline comment after it in an environment file: systemd keeps it as part of the
value.
