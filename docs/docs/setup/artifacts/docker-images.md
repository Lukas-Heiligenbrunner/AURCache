---
sidebar_position: 1
---

# Docker images

## Tags

| Image | What it is |
|---|---|
| `aurcache-server` | The server. This is what most setups want. |
| `aurcache-worker` | A build worker. Multi-arch (`amd64`, `arm64`, `arm/v7`). |
| `aurcache-worker-kube` | The Kubernetes worker, which builds each package in its own pod. Multi-arch (`amd64`, `arm64`, `arm/v7`). |
| `aurcache` | The hybrid compatibility image, for single-container compose files; see [Hybrid](../../workers/hybrid.md). |
| `aurcache-builder-v2` | Spawned per build by the Docker worker, which the hybrid image runs. |
| `aurcache-builder` | The image AURCache 0.5.0 builds in. No longer published; 0.5.0 keeps pulling the last one. |

Each is published as `:<version>` when its component is released, with
`:latest` for the newest release, and as `:git` for the current master
branch, which is also rebuilt weekly. The version is bare, such as `:0.7.0`.
Releases up to 0.6.0 carry the name of their git tag instead, such as
`:v0.6.0`.
`aurcache-builder-v2` holds no AURCache binary and has no releases: every
build from master is both `:git` and `:latest`.

The components have versions of their own. A release of `aurcache-worker`
publishes only that image and the demo worker, at its version. The hybrid
`aurcache` image follows the server's releases, at the server's version. It
bundles the Docker worker from the same commit, so a fix to that worker
reaches the hybrid image with the next server release.

The worker image is multi-arch: the same tag serves `linux/amd64`,
`linux/arm64` and `linux/arm/v7`, and a foreign-architecture worker is the same
image run emulated (see [Cross-arch builds](../../workers/split-chroot.md#building-for-another-architecture)).
The server image is multi-arch too, so it runs on e.g. a Raspberry Pi.

## Compose files

The repo ships several topologies under `compose/`:

| File | Use |
|---|---|
| `docker-compose.yaml` | The bundled single-host setup: server + one local worker. The turnkey default. |
| `docker-compose.remote-worker.yaml` | A worker for separate hardware or a foreign architecture, joining a server elsewhere. |
| `docker-compose.demo.yaml` | Public demo: server + dummy worker, no real builds. |
| `docker-compose.e2e*.yaml` | End-to-end test topologies. Not for deployment. |

`aurcli setup compose` writes these topologies with the same comments and
defaults — see [Docker Compose setup](../docker.md#generating-these-files).

Manifests for the same images on a cluster are under `kubernetes/`; see
[Kubernetes](../kubernetes.md).
