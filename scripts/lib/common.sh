# shellcheck shell=bash
# Helpers the scripts under scripts/ share. Sourced, never run; the caller sets
# REPO_ROOT to the checkout.

# A script's help text is its header comment: from the second line down to
# `set -euo`, with the comment markers stripped.
header_help() {
    sed -n '2,/^set -euo/p' "$1" | sed 's/^# \?//; $d'
}

# The PKGBUILDs are submodules of the AUR repositories they are published from,
# so a fresh clone has empty directories until they are checked out. Without
# this the failure is a confusing one deep inside makepkg or the image build,
# about a PKGBUILD that is simply not there.
require_packaging_submodules() {
    local missing=()
    local pkg
    for pkg in "$@"; do
        [[ -f "$REPO_ROOT/packaging/$pkg/PKGBUILD" ]] || missing+=("$pkg")
    done
    if ((${#missing[@]})); then
        echo "error: no PKGBUILD for: ${missing[*]}" >&2
        echo "       packaging/ holds git submodules of the AUR repositories." >&2
        echo "       Check them out with:  git submodule update --init" >&2
        exit 2
    fi
}

# Build with `cargo "$@"` and print the path of the executable target named
# `$1`. Cargo says where it put it: a path assumed under backend/target would
# miss a CARGO_TARGET_DIR, or find a stale binary there instead.
cargo_executable() {
    local name=$1
    shift
    local exe
    exe=$(cargo "$@" --message-format=json | python3 -c '
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("reason") == "compiler-artifact" and msg.get("executable") \
            and msg["target"]["name"] == sys.argv[1]:
        print(msg["executable"])' "$name")
    [[ -n $exe ]] || { echo "error: cargo built no executable named $name" >&2; return 1; }
    printf '%s\n' "$exe"
}

# Print the version of the crate in directory `$1`. The first `version` line of
# a manifest is the package's, because `[package]` comes first in each of them.
crate_version() {
    local version
    version=$(sed -n '/^version = "/{s/^version = "\(.*\)"$/\1/p;q}' "$1/Cargo.toml")
    [[ -n $version ]] || { echo "error: no version in $1/Cargo.toml" >&2; return 1; }
    printf '%s\n' "$version"
}

# Print the crates under backend/ that carry the version of component `$1`,
# separated by spaces. The first one is the crate whose version the component
# reports. Fail for a name that is not a component.
component_crates() {
    case $1 in
        aurcache-server) echo aurcache ;;
        aurcache-worker) echo aurcache-worker aurcache-worker-demo ;;
        aurcache-worker-docker | aurcache-worker-kube | aurcache-sandbox | aurcache-cli)
            echo "$1" ;;
        *) return 1 ;;
    esac
}

# Print the highest X.Y.Z among the release tags `$1-v<X.Y.Z>` on remote `$2`
# of the checkout at REPO_ROOT, or nothing when it has none.
newest_release() {
    git -C "$REPO_ROOT" ls-remote --tags --refs "$2" "refs/tags/$1-v*" |
        sed -n "s|^[0-9a-f]*\trefs/tags/$1-v\([0-9]*\.[0-9]*\.[0-9]*\)$|\1|p" |
        sort -V | tail -n1
}

# The GitHub repository that releases are tagged in and pull requests go to.
UPSTREAM_REPO=Lukas-Heiligenbrunner/AURCache

# Print the name of the remote of the checkout at REPO_ROOT that points at
# UPSTREAM_REPO, over HTTPS or SSH, for fetches and pushes. GitHub compares
# owner and repository names without case. The fetch URL counts as it is
# configured. The push URL counts as git expands it, after any `insteadOf`
# or `pushInsteadOf` rule, because the release goes there.
upstream_remote() {
    local remote url push_urls
    local pattern="(^|[@/])github\.com[:/]${UPSTREAM_REPO,,}(\.git)?/?$"
    for remote in $(git -C "$REPO_ROOT" remote); do
        url=$(git -C "$REPO_ROOT" config --get "remote.$remote.url") || continue
        [[ ${url,,} =~ $pattern ]] || continue
        push_urls=$(git -C "$REPO_ROOT" remote get-url --push --all "$remote") || continue
        # A remote can push to several URLs: each of them must be upstream.
        grep -qviE -- "$pattern" <<<"$push_urls" && continue
        printf '%s\n' "$remote"
        return 0
    done
    echo "error: no git remote fetches from and pushes to github.com/$UPSTREAM_REPO" >&2
    return 1
}

# Ask the question `$1` and succeed only when the answer is yes.
confirm() {
    local answer
    read -r -p "$1 [y/N] " answer
    [[ $answer == [yY] || $answer == [yY][eE][sS] ]]
}

# Print the error `$*` and exit.
die() {
    echo "error: $*" >&2
    exit 1
}
