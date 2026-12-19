#!/usr/bin/env bash
# Decide what an image workflow publishes for the ref that it runs on, and
# append it to $GITHUB_OUTPUT. For GitHub Actions, which sets the GITHUB_*
# variables:
#
#   build     `pull-request`, `master`, or the component of a pushed release
#             tag: `aurcache-server`, `aurcache-worker` or
#             `aurcache-worker-kube`. The other components have no image.
#   tag_args  The --tag options of build-images.sh: `pr-<PR_NUMBER>`, `git`,
#             or the release's version. The newest release of a component
#             also gets `latest`, so a fix to an older line keeps it.
#
# A release tag must name the version of the component's crate: the binaries
# built from any other tag report no release.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(dirname -- "$SCRIPT_DIR")"
readonly SCRIPT_DIR REPO_ROOT

# shellcheck source=scripts/lib/common.sh
. "$SCRIPT_DIR/lib/common.sh"

# Print the outputs for the release tag GITHUB_REF_NAME.
release_outputs() {
    local component=${GITHUB_REF_NAME%-v*}
    local crates crate version newest
    case $component in
        aurcache-server | aurcache-worker | aurcache-worker-kube) ;;
        *) die "$GITHUB_REF_NAME is not the release tag of a component with an image" ;;
    esac
    crates=$(component_crates "$component")
    crate=backend/${crates%% *}
    version=$(crate_version "$REPO_ROOT/$crate")
    [[ $GITHUB_REF_NAME == "$component-v$version" ]] ||
        die "$GITHUB_REF_NAME is not $component-v$version, the version of $crate"
    newest=$(newest_release "$component" origin)
    echo "build=$component"
    if [[ $version == "$newest" ]]; then
        echo "tag_args=--tag $version --tag latest"
    else
        echo "tag_args=--tag $version"
    fi
}

outputs() {
    if [[ $GITHUB_EVENT_NAME == pull_request ]]; then
        printf '%s\n' build=pull-request "tag_args=--tag pr-$PR_NUMBER"
    elif [[ $GITHUB_REF == refs/heads/master ]]; then
        printf '%s\n' build=master 'tag_args=--tag git'
    elif [[ $GITHUB_EVENT_NAME == push && $GITHUB_REF == refs/tags/* ]]; then
        release_outputs
    else
        die "nothing to publish for a $GITHUB_EVENT_NAME of $GITHUB_REF"
    fi
}

outputs | tee -a "$GITHUB_OUTPUT"
