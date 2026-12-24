#!/usr/bin/env bash
# Update the AUR package of a component to its newest release.
#
#   scripts/release-aur.sh [--dry-run] [--no-build] <component>
#
# Run it after scripts/release.sh has pushed the tag `<component>-v<version>`
# to GitHub: the PKGBUILD downloads the tarball of that tag. The component is
# aurcache-server, aurcache-worker, aurcache-worker-docker, aurcache-sandbox
# or aurcache-cli. Each is an AUR repository, checked out as a submodule under
# packaging/.
#
# The script checks out the AUR's master in packaging/<component>. It sets
# the version of the newest tag of the component, points the source at that
# tag, and updates the checksums and .SRCINFO. Then it builds the package in a
# clean chroot (extra-x86_64-build), with the sandbox of the AUR built first
# when the package depends on it. After a confirmation, it commits and pushes
# to the AUR, and opens a pull request on GitHub that points the submodule at
# the new commit.
#
# The script changes only the version and the source. If a release needs
# another PKGBUILD change, such as a new dependency, push that change to the
# AUR first. Push it under the old version, with a pkgrel bump. Then run the
# script. It refuses to release a package that depends on one exact version
# of aurcache-sandbox, or the sandbox while the AUR's server does.
#
# It refuses to start while packaging/<component> has changes that are not
# committed, or commits that the AUR's master does not have. Run it again to
# finish a run that stopped after the push to the AUR: it then only pushes the
# branch of the pull request and opens the pull request. When a pull request
# is open or merged already, it does nothing.
#
#   --no-build  Do not build the package in a clean chroot.
#   --dry-run   Edit the PKGBUILD and .SRCINFO, show the diff, and stop.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(dirname -- "$SCRIPT_DIR")"
readonly SCRIPT_DIR REPO_ROOT

# shellcheck source=scripts/lib/common.sh
. "$SCRIPT_DIR/lib/common.sh"

readonly COMPONENTS=(aurcache-server aurcache-worker aurcache-worker-docker aurcache-sandbox aurcache-cli)

usage() {
    header_help "${BASH_SOURCE[0]}"
}

# Check out the AUR's master in the package repository `$1`. Refuse while it
# has changes that are not committed, or commits that the AUR's master does
# not have, because the script would discard them. Files that git does not
# track are left alone: makepkg downloads its sources beside the PKGBUILD.
checkout_aur_master() {
    local dir=$1
    git -C "$dir" fetch --quiet origin
    if [[ -n $(git -C "$dir" status --porcelain --untracked-files=no) ]]; then
        die "$dir has changes that are not committed." \
            "To discard the edits of an earlier run:  git -C $dir checkout -- PKGBUILD .SRCINFO"
    fi
    if [[ -n $(git -C "$dir" rev-list -n1 HEAD --not origin/master) ]]; then
        die "$dir has commits that are not on the AUR's master. Push them to the AUR," \
            "or drop them:  git -C $dir checkout --detach origin/master"
    fi
    git -C "$dir" checkout --quiet --detach origin/master
}

# Print the field `$1` (such as pkgver) of the .SRCINFO on standard input.
srcinfo_field() {
    sed -n "s/^\t$1 = //p"
}

# Succeed when the .SRCINFO on standard input depends on one exact version of
# aurcache-sandbox.
pins_sandbox() {
    grep -q $'^\tdepends = aurcache-sandbox='
}

# Say that the AUR's package `$1` pins aurcache-sandbox to one version, and
# how to replace the pin, and exit. With the pin, a release of the sandbox or
# of the package leaves the package uninstallable.
refuse_sandbox_pin() {
    local package=$1
    cat >&2 <<EOF
error: the AUR's $package depends on one exact version of aurcache-sandbox.
       Before any release of aurcache-sandbox or $package, replace the pin by
       hand, in a commit on the AUR's $package: depend on the oldest sandbox
       that works, such as 'aurcache-sandbox>=0.6.0', bump pkgrel and
       regenerate .SRCINFO. Then point packaging/$package at that commit in
       a pull request. See design/in-progress/worker-protocol-versioning.md,
       "Packaging".
EOF
    exit 1
}

# Refuse to release component `$1` while a package pins aurcache-sandbox to
# one version: the component's own package, or the server's for the sandbox.
check_sandbox_pins() {
    local component=$1
    if pins_sandbox <"$REPO_ROOT/packaging/$component/.SRCINFO"; then
        refuse_sandbox_pin "$component"
    fi
    [[ $component == aurcache-sandbox ]] || return 0
    local server_dir=$REPO_ROOT/packaging/aurcache-server srcinfo
    require_packaging_submodules aurcache-server
    git -C "$server_dir" fetch --quiet origin
    srcinfo=$(git -C "$server_dir" show origin/master:.SRCINFO)
    if pins_sandbox <<<"$srcinfo"; then
        refuse_sandbox_pin aurcache-server
    fi
}

# Succeed when the package in directory `$1` depends on aurcache-sandbox.
depends_on_sandbox() {
    grep -Eq $'^\t(make)?depends = aurcache-sandbox([<>=]|$)' "$1/.SRCINFO"
}

# Point the PKGBUILD `$1` at release `$2`.
# shellcheck disable=SC2016 # `$pkgname` and `$pkgver` are the PKGBUILD's own.
edit_pkgbuild() {
    local pkgbuild=$1 version=$2
    # GitHub names the top directory of a tag tarball `<repository>-<tag>`,
    # and strips the `v` only from a tag that starts with it.
    sed -i \
        -e "s/^pkgver=.*/pkgver=$version/" \
        -e 's/^pkgrel=.*/pkgrel=1/' \
        -e 's|/archive/refs/tags/[^"]*\.tar\.gz"|/archive/refs/tags/$pkgname-v$pkgver.tar.gz"|' \
        -e 's|^_srcdir=.*|_srcdir="AURCache-$pkgname-v$pkgver"|' \
        "$pkgbuild"
    if ! grep -q '/archive/refs/tags/$pkgname-v$pkgver.tar.gz"' "$pkgbuild" ||
        ! grep -q '^_srcdir="AURCache-$pkgname-v$pkgver"$' "$pkgbuild"; then
        die "$pkgbuild has no source or _srcdir in the expected form"
    fi
}

# Update the checksums and .SRCINFO of the package in directory `$1`, at
# version `$2`. updpkgsums downloads the tarball of the tag.
update_metadata() {
    local dir=$1 version=$2
    (cd "$dir" && updpkgsums && makepkg --printsrcinfo >.SRCINFO)
    [[ $(srcinfo_field pkgver <"$dir/.SRCINFO") == "$version" ]] || die "$dir/.SRCINFO is not at $version"
}

# Build the package in directory `$1` in a clean chroot, so that a PKGBUILD
# that does not build never reaches the AUR. The build runs in a copy: a
# package left in the package directory would stop the next tree build
# (build-from-tree.sh), which runs makepkg there without -f. The chroot has
# only Arch's own repositories, so a package that depends on aurcache-sandbox
# gets one built first from the AUR's master in the package repository `$2`.
build_package() {
    local dir=$1 sandbox_dir=$2
    local makechrootpkg_args=()
    BUILD_DIR=$(mktemp -d)
    trap 'rm -rf "$BUILD_DIR"' EXIT
    if depends_on_sandbox "$dir"; then
        require_packaging_submodules aurcache-sandbox
        mkdir "$BUILD_DIR/sandbox"
        git -C "$sandbox_dir" fetch --quiet origin
        git -C "$sandbox_dir" archive origin/master | tar -x -C "$BUILD_DIR/sandbox"
        (cd "$BUILD_DIR/sandbox" && PKGDEST=$BUILD_DIR/sandbox extra-x86_64-build)
        # A glob, because the chroot's PKGEXT can differ from the host's. It also
        # matches the signature and the namcap log, `<archive>-namcap.log`.
        local archive
        for archive in "$BUILD_DIR"/sandbox/*.pkg.tar*; do
            if [[ -f $archive && $archive != *.sig && $archive != *.log ]]; then
                makechrootpkg_args+=(-I "$archive")
            fi
        done
        ((${#makechrootpkg_args[@]})) || die "the sandbox build left no package in $BUILD_DIR/sandbox"
    fi
    cp -R "$dir" "$BUILD_DIR/package"
    rm -rf "$BUILD_DIR/package/.git"
    (cd "$BUILD_DIR/package" && extra-x86_64-build -- "${makechrootpkg_args[@]}")
}

# Create a commit on remote `$1`'s master that points packaging/`$2` at the
# commit `$4` of release `$3`, and print it. A separate index keeps the
# checkout, which other work can share, as it is.
commit_gitlink() {
    local remote=$1 component=$2 version=$3 sha=$4
    local base index tree commit
    git -C "$REPO_ROOT" fetch --quiet "$remote" master
    base=$(git -C "$REPO_ROOT" rev-parse FETCH_HEAD)
    index=$(git -C "$REPO_ROOT" rev-parse --path-format=absolute --git-path release-aur.index)
    GIT_INDEX_FILE=$index git -C "$REPO_ROOT" read-tree "$base"
    GIT_INDEX_FILE=$index git -C "$REPO_ROOT" update-index --cacheinfo "160000,$sha,packaging/$component"
    tree=$(GIT_INDEX_FILE=$index git -C "$REPO_ROOT" write-tree)
    rm -f "$index"
    commit=$(git -C "$REPO_ROOT" commit-tree "$tree" -p "$base" \
        -m "Point packaging/$component at $version" \
        -m "The AUR package now builds the $component-v$version tag.")
    printf '%s\n' "$commit"
}

# Print the URL of the open or merged pull request of branch `$1`, if any.
pull_request_url() {
    gh pr list --repo "$UPSTREAM_REPO" --head "$1" --state all --json url,state \
        --jq '.[] | select(.state != "CLOSED") | .url'
}

# Push branch `$2` to remote `$1`, pointing packaging/`$3` at its checked-out
# commit, the release `$4`, and open a pull request for it. A branch that an
# earlier run made, here or on the remote, is used again.
open_pull_request() {
    local remote=$1 branch=$2 component=$3 version=$4
    local dir="$REPO_ROOT/packaging/$component"
    local sha pkgrel
    sha=$(git -C "$dir" rev-parse HEAD)
    pkgrel=$(srcinfo_field pkgrel <"$dir/.SRCINFO")
    if ! git -C "$REPO_ROOT" rev-parse -q --verify "refs/heads/$branch" >/dev/null; then
        if git -C "$REPO_ROOT" ls-remote --exit-code "$remote" "refs/heads/$branch" >/dev/null; then
            git -C "$REPO_ROOT" fetch --quiet "$remote" "refs/heads/$branch:refs/heads/$branch"
        else
            git -C "$REPO_ROOT" branch "$branch" "$(commit_gitlink "$remote" "$component" "$version" "$sha")"
        fi
    fi
    [[ $(git -C "$REPO_ROOT" rev-parse "$branch:packaging/$component") == "$sha" ]] ||
        die "branch $branch points packaging/$component at another commit than $sha." \
            "Delete it (git -C $REPO_ROOT branch -D $branch, and git -C $REPO_ROOT" \
            "push $remote --delete $branch if it is there) and run again"
    git -C "$REPO_ROOT" push "$remote" "refs/heads/$branch"
    gh pr create --repo "$UPSTREAM_REPO" --base master --head "$branch" \
        --title "Point packaging/$component at $version" \
        --body "The AUR package \`$component\` is now at $version-$pkgrel, built from the \`$component-v$version\` tag."
}

main() {
    local dry_run=0 build=1
    local positional=()
    while (($#)); do
        case $1 in
            --dry-run) dry_run=1; shift ;;
            --no-build) build=0; shift ;;
            -h | --help) usage; exit 0 ;;
            -*) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
            *) positional+=("$1"); shift ;;
        esac
    done
    if ((${#positional[@]} != 1)); then
        usage >&2
        exit 2
    fi
    local component=${positional[0]}
    [[ " ${COMPONENTS[*]} " == *" $component "* ]] || die "no AUR package for $component"
    # Checked first, so that a missing tool cannot stop the script after the
    # push to the AUR.
    local tool
    for tool in gh updpkgsums makepkg $( ((build)) && echo extra-x86_64-build); do
        command -v "$tool" >/dev/null || die "$tool is not installed"
    done
    require_packaging_submodules "$component"

    local remote version
    remote=$(upstream_remote)
    version=$(newest_release "$component" "$remote")
    [[ -n $version ]] || die "no $component-v* tag on $remote: run scripts/release.sh first"
    echo "==> $component $version"

    local dir="$REPO_ROOT/packaging/$component"
    local sandbox_dir="$REPO_ROOT/packaging/aurcache-sandbox"
    local branch="packaging-$component-$version"
    checkout_aur_master "$dir"
    if [[ $(srcinfo_field pkgver <"$dir/.SRCINFO") == "$version" ]]; then
        echo "==> the AUR already has $component $version"
        local existing
        existing=$(pull_request_url "$branch")
        if [[ -n $existing ]]; then
            echo "==> $branch already has a pull request: $existing"
            exit 0
        fi
        if ((dry_run)); then
            echo "==> dry run: no pull request is opened."
            exit 0
        fi
        confirm "Open a pull request on GitHub that points packaging/$component at it?" ||
            { echo "==> no pull request opened."; exit 1; }
    else
        check_sandbox_pins "$component"
        edit_pkgbuild "$dir/PKGBUILD" "$version"
        update_metadata "$dir" "$version"
        git -C "$dir" --no-pager diff

        if ((dry_run)); then
            echo "==> dry run: nothing is built, committed or pushed."
            echo "    To undo the edits:  git -C $dir checkout -- PKGBUILD .SRCINFO"
            exit 0
        fi
        if ((build)); then
            build_package "$dir" "$sandbox_dir"
        fi

        git -C "$dir" add PKGBUILD .SRCINFO
        git -C "$dir" commit --quiet -m "$component $version-1"
        if ! confirm "Push $component $version-1 to the AUR, and open a pull request for it on GitHub?"; then
            echo "==> not pushed. To undo the commit:  git -C $dir checkout --detach origin/master"
            exit 1
        fi
        local pushurl
        pushurl=$(git -C "$REPO_ROOT" config -f .gitmodules --get "submodule.packaging/$component.pushurl")
        git -C "$dir" push "$pushurl" HEAD:refs/heads/master
    fi

    open_pull_request "$remote" "$branch" "$component" "$version"
}

main "$@"
