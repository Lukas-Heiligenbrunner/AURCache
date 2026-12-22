#!/bin/bash
# AURCache hybrid (compatibility) entrypoint: run the server and one embedded
# build worker in a single container.
#
# This exists so a pre-remote-worker compose file keeps building
# packages after an upgrade with no edits. The split `aurcache-server` +
# `aurcache-worker` images are the supported setup.
#
# Everything temporary about the compatibility path lives in this script — the
# shared secret, the build-mode inference, the supervision. The worker binary
# does not know it is embedded, so retiring this image retires the whole
# mechanism with it.
#
# The embedded worker is the Docker worker, the one closest to what
# these deployments ran before: a container per package, spawned over a Docker
# socket. That keeps the old requirements the old requirements -- no new
# kernel, no loop devices, foreign architectures through binfmt as before.
set -uo pipefail

log() { printf '[hybrid] %s\n' "$*" >&2; }

# The port that the server listens on for the variable named $1, in decimal:
# its value when that is a port number, else $2, the default that the server
# takes too. A port number is what the server's u16 parse takes after a trim:
# ASCII digits with an optional leading `+` and leading zeros, from 1 to
# 65535.
listen_port() {
    local value="${!1:-}"
    value="${value#"${value%%[![:space:]]*}"}"
    value="${value%"${value##*[![:space:]]}"}"
    local digits="${value#+}"
    digits="${digits#"${digits%%[!0]*}"}"
    if [[ "$value" =~ ^\+?[0123456789]+$ ]] && ((${#digits} >= 1 && ${#digits} <= 5)) &&
        ((digits <= 65535)); then
        echo "$digits"
    else
        echo "$2"
    fi
}

# ---------------------------------------------------------------------------
# Trust between the two processes.
#
# The embedded worker enrolls over the ordinary mTLS path — real CSR, real
# certificate, real worker row — and is auto-approved by a shared secret that
# never leaves this container. Regenerating it per boot is harmless: the token
# only ever approves a *pending* worker, so it cannot re-approve one that was
# revoked, nor disturb one already approved.
# ---------------------------------------------------------------------------
export AURCACHE_ENROLLMENT_TOKEN="${AURCACHE_ENROLLMENT_TOKEN:-$(head -c 32 /dev/urandom | base64 | tr -d '\n')}"
# The worker dials the server's own worker listener, on whichever port the
# server was given.
export AURCACHE_URL="${AURCACHE_URL:-https://localhost:$(listen_port AURCACHE_WORKER_PORT 8083)}"
# Builds fetch dependencies from the server's own repository listener: the
# public URL has the port and path pacman clients use, which need not be served
# in here. localhost reaches it only while builds share this container's
# network, so a network the operator names, or a repository address they set,
# is left alone. Checked before DinD sets its own network below.
if [ -z "${AURCACHE_REPO_URL:-}${AURCACHE_REPO_HOST:-}${AURCACHE_BUILDER_NETWORK:-}" ]; then
    AURCACHE_REPO_URL="http://localhost:$(listen_port AURCACHE_REPO_PORT 8081)"
    export AURCACHE_REPO_URL
fi
# Proves to the server that the worker presenting it is this container's own,
# so its row is re-keyed rather than duplicated when the worker comes back under
# a new identity -- which it does whenever the container is recreated with fresh
# anonymous volumes, as TrueNAS does on every start. Always generated, never
# taken from the environment: a value an operator set could be handed to a
# remote worker, which would then take over the embedded worker's row.
AURCACHE_EMBEDDED_WORKER_SECRET="$(head -c 32 /dev/urandom | base64 | tr -d '\n')"
export AURCACHE_EMBEDDED_WORKER_SECRET
# The worker dials the server as `localhost`, so the listener's certificate has
# to be valid for it -- whatever names were set for workers elsewhere.
case ",${AURCACHE_TLS_SANS:-}," in
*,localhost,*) ;;
*) AURCACHE_TLS_SANS="${AURCACHE_TLS_SANS:+$AURCACHE_TLS_SANS,}localhost" ;;
esac
export AURCACHE_TLS_SANS

# Name the embedded worker for what it is.
#
# Its default name is the hostname, which inside Docker is the container id --
# so every recreate produced a row called something like `b3f4a648533a`, and the
# Workers page read as a crowd of strangers rather than one worker that had come
# back. It is not a machine anyone chose to add; it is the one that ships in the
# box, and it should say so. Still overridable for a host running more than one.
export WORKER_NAME="${WORKER_NAME:-bundled}"

# The pre-worker setting, under its new name. It was the server's cap on builds
# at once; it is now the worker's own concurrency, which is the same thing
# here, where the server has exactly one worker.
if [ -n "${MAX_CONCURRENT_BUILDS:-}" ] && [ -z "${WORKER_CONCURRENCY:-}" ]; then
    export WORKER_CONCURRENCY_DEFAULT="${WORKER_CONCURRENCY_DEFAULT:-$MAX_CONCURRENT_BUILDS}"
fi

# ---------------------------------------------------------------------------
# Which Docker API the builder talks to.
#
# `BUILD_ARTIFACT_DIR` is not a hint — in the pre-worker code it *was* the
# definition of host build mode (`get_build_mode()` branched on exactly this).
# So a deployment that sets it mounted the host's Docker socket, and the builder
# uses that. Everything else was DinD mode: a privileged container running its
# own Podman behind a Docker-compatible socket, which is what happens here too.
# ---------------------------------------------------------------------------
declare -a PIDS=()
WORKER=1

if [ -n "${BUILD_ARTIFACT_DIR:-}" ]; then
    log "host build mode: building against the mounted Docker socket"
else
    log "DinD build mode: starting Podman"
    podman system service --time=0 unix:///var/run/docker.sock &
    PIDS+=($!)
    for _ in $(seq 50); do
        [ -S /var/run/docker.sock ] && podman info >/dev/null 2>&1 && break
        sleep 0.2
    done
    if ! podman info >/dev/null 2>&1; then
        log "ERROR: Podman cannot run in this container, so no packages can be"
        log "       built here."
        log ""
        log "       Add 'privileged: true' to this service in your compose file"
        log "       and recreate it, as the single-container setup always needed."
        log "       If your setup instead mounts the Docker socket, set"
        log "       BUILD_ARTIFACT_DIR as it was before upgrading."
        log ""
        log "       Starting the server alone; the web UI will be reachable and"
        log "       will report that no worker is available."
        WORKER=""
    fi
    # Podman runs in this container, so its "host" network is this container's
    # own: builds reach the repository at localhost, as they do through
    # `container:<id>` against a host daemon -- which is the builder's default,
    # and names a container this Podman has never heard of.
    export AURCACHE_BUILDER_NETWORK="${AURCACHE_BUILDER_NETWORK:-host}"
    # And the build directory is one path, seen the same way from both sides.
    # Outside /app: its contents only last a build, and a mounted /app is
    # the server's, which outlives this worker. The worker makes it, so one
    # place covers every deployment, standalone workers included.
    export BUILD_ARTIFACT_DIR=/var/lib/aurcache-builds
    export BUILD_ARTIFACT_DIR_LOCAL=/var/lib/aurcache-builds
fi

# ---------------------------------------------------------------------------
# Supervision. Several processes, one PID 1: if any exits, bring the container
# down so the restart policy applies. A container that stays up while silently
# building nothing is the failure this whole image exists to prevent.
# ---------------------------------------------------------------------------
shutdown() {
    trap - TERM INT
    for pid in "${PIDS[@]}"; do kill -TERM "$pid" 2>/dev/null; done
    wait
}
trap shutdown TERM INT

log "starting AURCache server"
# Close the server's state to other users; see private-state.sh.
/usr/local/bin/aurcache-private-state
/usr/bin/aurcache &
PIDS+=($!)

if [ -n "$WORKER" ]; then
    log "starting embedded worker: Docker worker"
    log "NOTE: the hybrid image is a compatibility image. New setups use the separate"
    log "      aurcache-server and aurcache-worker images."
    # The worker reaches this container's own server over loopback, so it
    # learns the CA afresh on every start instead of trusting the copy it
    # cached on first use. That copy is stale whenever the CA was replaced, and
    # would keep the worker out for good ("invalid peer certificate:
    # BadSignature") while its identity, kept in another volume, still works.
    rm -f "$WORKER_DATA_DIR/ca-cert.pem"
    # Root, as the pre-worker server was: it drives a root-owned socket, and
    # runs no build code itself -- each build runs in a container of its own.
    # Approved by the token above. An enrollment directory set for workers
    # beside this container is the server's to read, not this one's to write.
    env -u AURCACHE_ENROLLMENT_DIR /usr/bin/aurcache-worker-docker run &
    PIDS+=($!)
fi

wait -n
status=$?
log "a supervised process exited (status $status); shutting down"
shutdown
exit "$status"
