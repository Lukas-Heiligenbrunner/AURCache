#!/usr/bin/env bash
# Release one or more components: bump their versions, commit, tag, and push.
#
#   scripts/release.sh [--no-push] <component> <version> [<component> <version>...]
#
# The components are aurcache-server, aurcache-worker (the demo worker comes
# with it), aurcache-worker-docker, aurcache-worker-kube, aurcache-sandbox and
# aurcache-cli. A version is X.Y.Z: a pkgver cannot hold a pre-release part.
#
# The script works only on a clean `master` that is the same as `master` on
# GitHub. The version must be greater than the version of the component's
# crate, which is its last release. The script sets `version` in
# the crates of each component, refreshes the Cargo.lock files, makes one
# commit ("Release aurcache-server 0.7.0, aurcache-worker 0.7.0") and tags it
# `<component>-v<version>` for each component. After a confirmation, it
# pushes the commit and the tags. The tags start the image builds, or the
# CLI archives.
#
# With aurcache-cli, when aurcache-common or aurcache-client changed since the
# last CLI release, the same commit bumps both to their next breaking version.
# Before the push, `cargo publish --dry-run` checks the crates. After the push,
# the script publishes those libraries and the CLI to crates.io.
#
# --no-push commits and tags locally, and then stops: it does not push or
# publish. The script prints how to undo the commit and the tags. When the
# check with `cargo publish --dry-run`, the push or the publishing fails, the
# script prints what is done and the commands that finish or undo it. A
# failure before the commit leaves the edited manifests and lock files:
# `git checkout -- backend frontend-rs` restores them.
#
# Then update each AUR package with scripts/release-aur.sh <component>, the
# sandbox first.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(dirname -- "$SCRIPT_DIR")"
readonly SCRIPT_DIR REPO_ROOT
BACKEND="$REPO_ROOT/backend"
readonly BACKEND

# shellcheck source=scripts/lib/common.sh
. "$SCRIPT_DIR/lib/common.sh"

# The libraries that are published to crates.io with the CLI, in the order
# that they depend on each other.
readonly LIBRARIES=(aurcache-common aurcache-client)

# GitHub starts no workflow for the tags of a push that has more tags than
# this.
readonly MAX_TAGS_PER_PUSH=3

# What the release changes, filled in by main: the tags, one per component,
# and the crates to publish to crates.io, in order.
TAGS=()
PUBLISH=()

usage() {
    header_help "${BASH_SOURCE[0]}"
}

# Succeed when version `$1` comes after version `$2`.
version_gt() {
    [[ $1 != "$2" && $(printf '%s\n' "$1" "$2" | sort -V | tail -n1) == "$1" ]]
}

# Refuse unless HEAD is a clean `master` that is the same as `master` on
# remote `$1`. Submodules that differ only in the working tree are allowed:
# the release commits none of them. Staged changes are not.
check_master() {
    local remote=$1
    local branch
    branch=$(git -C "$REPO_ROOT" symbolic-ref --short -q HEAD) || true
    [[ $branch == master ]] || die "not on master (on ${branch:-a detached HEAD})"
    git -C "$REPO_ROOT" diff --cached --quiet --ignore-submodules=none ||
        die "the index has staged changes"
    if [[ -n $(git -C "$REPO_ROOT" status --porcelain --untracked-files=no --ignore-submodules=all) ]]; then
        die "the checkout has changes that are not committed"
    fi
    local upstream_master
    upstream_master=$(git -C "$REPO_ROOT" ls-remote "$remote" refs/heads/master | cut -f1)
    [[ $(git -C "$REPO_ROOT" rev-parse HEAD) == "$upstream_master" ]] && return 0
    # A release that was not pushed: pushing master alone would start no tag
    # run, so undo it and release again.
    if [[ $(git -C "$REPO_ROOT" rev-parse -q --verify HEAD~1) == "$upstream_master" &&
        $(git -C "$REPO_ROOT" log -1 --format=%s) == "Release "* ]]; then
        die "master has a release commit that is not pushed. Undo it with" \
            "git tag -d \$(git tag --points-at HEAD) && git reset --keep HEAD~1, and run again"
    fi
    die "master is not $remote/master ($upstream_master): pull or push first"
}

# Set the package version of crate `$1` to `$2`.
set_crate_version() {
    sed -i "0,/^version = \".*\"$/s//version = \"$2\"/" "$BACKEND/$1/Cargo.toml"
    [[ $(crate_version "$BACKEND/$1") == "$2" ]] || die "could not set the version of $1"
}

# Succeed when a library published with the CLI changed since the last CLI
# release, or when there is no CLI release yet.
libraries_changed() {
    local last
    last=$(git -C "$REPO_ROOT" describe --tags --abbrev=0 --match 'aurcache-cli-v*' HEAD 2>/dev/null) ||
        return 0
    local paths=("${LIBRARIES[@]/#/backend/}")
    ! git -C "$REPO_ROOT" diff --quiet "$last" HEAD -- "${paths[@]}"
}

# Print the next breaking version after `$1`: 0.6.2 -> 0.7.0, 1.2.3 -> 2.0.0.
next_breaking() {
    local major minor
    IFS=. read -r major minor _ <<<"$1"
    if ((major == 0)); then
        echo "0.$((minor + 1)).0"
    else
        echo "$((major + 1)).0.0"
    fi
}

# Print the caret requirement that version `$1` alone matches among breaking
# releases: 0.7.0 -> 0.7, 2.0.0 -> 2.
caret_requirement() {
    local major minor
    IFS=. read -r major minor _ <<<"$1"
    if ((major == 0)); then echo "0.$minor"; else echo "$major"; fi
}

# Set the version of the libraries to `$1`, and the requirements on them at the
# top of `[workspace.dependencies]`.
set_library_version() {
    local version=$1
    local requirement library
    requirement=$(caret_requirement "$version")
    for library in "${LIBRARIES[@]}"; do
        set_crate_version "$library" "$version"
        sed -i "s/^\($library = { version = \"\)[^\"]*\"/\1$requirement\"/" "$BACKEND/Cargo.toml"
        grep -q "^$library = { version = \"$requirement\"" "$BACKEND/Cargo.toml" ||
            die "no requirement on $library in backend/Cargo.toml"
    done
}

# Update the versions of the workspace's own crates in the Cargo.lock of the
# workspace whose manifest is `$1`, and nothing else. In the frontend's, the
# path dependencies on the libraries count as its own.
refresh_lock() {
    cargo update --offline --quiet --workspace --manifest-path "$1"
}

# Commit the changes under backend/ and frontend-rs/ as the release of TAGS,
# and tag the commit with each of TAGS. check_master proved that the checkout
# had no other changes.
commit_and_tag() {
    local releases=() tag subject
    for tag in "${TAGS[@]}"; do releases+=("${tag%-v*} ${tag##*-v}"); done
    subject="Release $(printf '%s, ' "${releases[@]}")"
    git -C "$REPO_ROOT" commit --quiet -m "${subject%, }" -- backend frontend-rs
    for tag in "${TAGS[@]}"; do
        git -C "$REPO_ROOT" tag -a "$tag" -m "${tag%-v*} ${tag##*-v}"
    done
}

# Print how to remove the release commit and TAGS again.
print_undo() {
    echo "To undo it:  git tag -d ${TAGS[*]} && git reset --keep HEAD~1"
}

# Print the commands that publish the crates in PUBLISH one by one, in order.
# They run in a worktree at the release, so that they publish it and not what
# is checked out later. Cargo refuses a version that is on crates.io already,
# so after a failure only the ones that are not there yet are left to run.
print_publish() {
    local dir crate
    dir="$(dirname -- "$REPO_ROOT")/${TAGS[0]}"
    echo "    git -C $REPO_ROOT worktree add $dir ${TAGS[0]}"
    for crate in "${PUBLISH[@]}"; do echo "    (cd $dir/backend && cargo publish -p $crate)"; done
    echo "    git -C $REPO_ROOT worktree remove $dir"
}

# Print how to update the AUR packages of TAGS. The sandbox comes first,
# because release-aur.sh builds the others with the AUR's sandbox.
print_aur() {
    local tag components=()
    for tag in "${TAGS[@]}"; do
        [[ -d $REPO_ROOT/packaging/${tag%-v*} ]] || continue
        if [[ $tag == aurcache-sandbox-v* ]]; then
            components=("${tag%-v*}" "${components[@]}")
        else
            components+=("${tag%-v*}")
        fi
    done
    ((${#components[@]})) || return 0
    echo "==> next, update the AUR packages, in this order:"
    printf '    scripts/release-aur.sh %s\n' "${components[@]}"
}

# Run `cargo publish` with `$@` on the crates in PUBLISH. Cargo publishes them
# in the order that they depend on each other, and waits for each to be in the
# index. A dry run resolves a crate that is not on crates.io yet against the
# others that it publishes.
cargo_publish() {
    local args=() crate
    for crate in "${PUBLISH[@]}"; do args+=(-p "$crate"); done
    (cd "$BACKEND" && cargo publish "$@" "${args[@]}")
}

# Check with `cargo publish --dry-run` what PUBLISH would publish. On a
# failure, print how to undo the release commit, and exit.
check_publish() {
    ((${#PUBLISH[@]})) || return 0
    echo "==> checking what would be published to crates.io: ${PUBLISH[*]}"
    cargo_publish --dry-run && return
    echo "==> cargo publish --dry-run failed: nothing is pushed."
    print_undo
    exit 1
}

# After a confirmation, push the release commit to master on remote `$1`,
# with the first MAX_TAGS_PER_PUSH of TAGS in one atomic push, so that no tag
# names a commit that master does not have. Then push the other tags, the same
# number at a time. On a refusal or a failure, print how to finish or undo
# the release, and exit.
push_release() {
    local remote=$1
    if ! confirm "Push the commit to master and ${TAGS[*]}, on $remote?"; then
        echo "==> not pushed."
        print_undo
        exit 1
    fi
    # Each push, as the refs to give `git push`, separated by spaces.
    local pushes=() i batch
    for ((i = 0; i < ${#TAGS[@]}; i += MAX_TAGS_PER_PUSH)); do
        batch=("${TAGS[@]:i:MAX_TAGS_PER_PUSH}")
        pushes+=("${batch[*]/#/refs/tags/}")
    done
    pushes[0]="$(git -C "$REPO_ROOT" rev-parse HEAD):refs/heads/master ${pushes[0]}"
    local refs
    for ((i = 0; i < ${#pushes[@]}; i++)); do
        read -r -a refs <<<"${pushes[i]}"
        git -C "$REPO_ROOT" push --atomic --no-follow-tags "$remote" "${refs[@]}" && continue
        if ((i == 0)); then
            check_master_moved "$remote"
            echo "==> the push failed: nothing is pushed. To push the commit and ${TAGS[*]}:"
        else
            echo "==> master and ${TAGS[*]:0:i * MAX_TAGS_PER_PUSH} are pushed," \
                "but not ${TAGS[*]:i * MAX_TAGS_PER_PUSH}. To push them:"
        fi
        local rest
        for rest in "${pushes[@]:i}"; do echo "    git -C $REPO_ROOT push --atomic --no-follow-tags $remote $rest"; done
        if ((${#PUBLISH[@]})); then
            echo "    Then publish to crates.io:"
            print_publish
        fi
        print_aur
        ((i)) || print_undo
        exit 1
    done
}

# After a failed push of the release commit to remote `$1`: when the remote's
# master is no longer the parent of the release commit, say so, print how to
# undo the release, and exit. Another push of it would only fail again.
check_master_moved() {
    local remote=$1
    local master
    master=$(git -C "$REPO_ROOT" ls-remote "$remote" refs/heads/master | cut -f1) || return 0
    [[ -n $master && $master != "$(git -C "$REPO_ROOT" rev-parse HEAD~1)" ]] || return 0
    echo "==> master moved on $remote: nothing is pushed."
    print_undo
    echo "Then pull master, and run the release again."
    exit 1
}

# Publish the crates in PUBLISH to crates.io. On a failure, print the
# commands that finish it, and exit.
publish_crates() {
    ((${#PUBLISH[@]})) || return 0
    echo "==> publishing to crates.io: ${PUBLISH[*]}"
    cargo_publish && return
    echo "==> ${TAGS[*]} pushed, but publishing failed. To finish, run those that are not on crates.io yet:"
    print_publish
    print_aur
    exit 1
}

# Refuse to release component `$1` at version `$2` unless both are valid, the
# version is above its crate's, and its tag is free. Add the tag to TAGS. The
# caller fetches the tags first.
check_release() {
    local component=$1 version=$2
    local crates current
    crates=$(component_crates "$component") || die "unknown component: $component"
    [[ " ${TAGS[*]} " != *" $component-v"* ]] || die "$component is given twice"
    [[ $version =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] ||
        die "version $version is not X.Y.Z without leading zeros"
    current=$(crate_version "$BACKEND/${crates%% *}")
    version_gt "$version" "$current" ||
        die "$version is not greater than $current, the version of ${crates%% *}"
    ! git -C "$REPO_ROOT" rev-parse -q --verify "refs/tags/$component-v$version" >/dev/null ||
        die "tag $component-v$version exists"
    # The hybrid image bundles the server and the container worker, so their
    # tags go first: both are then on the commit when the server's run starts.
    case $component in
        aurcache-server | aurcache-worker-docker) TAGS=("$component-v$version" "${TAGS[@]}") ;;
        *) TAGS+=("$component-v$version") ;;
    esac
}

# Set the version of the crates of the release tag `$1`.
bump_component() {
    local component=${1%-v*} version=${1##*-v}
    local crates crate
    read -r -a crates <<<"$(component_crates "$component")"
    for crate in "${crates[@]}"; do set_crate_version "$crate" "$version"; done
}

# Add the CLI to PUBLISH. When the libraries changed since the last CLI
# release, bump them to their next breaking version and add them first.
prepare_cli_publish() {
    PUBLISH+=(aurcache-cli)
    libraries_changed || return 0
    local version
    version=$(next_breaking "$(crate_version "$BACKEND/${LIBRARIES[0]}")")
    echo "==> ${LIBRARIES[*]} changed since the last CLI release: $version"
    set_library_version "$version"
    PUBLISH=("${LIBRARIES[@]}" "${PUBLISH[@]}")
}

main() {
    local push=1
    local positional=()
    while (($#)); do
        case $1 in
            --no-push) push=0; shift ;;
            -h | --help) usage; exit 0 ;;
            -*) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
            *) positional+=("$1"); shift ;;
        esac
    done
    if ((${#positional[@]} == 0 || ${#positional[@]} % 2)); then
        usage >&2
        exit 2
    fi

    local remote i
    remote=$(upstream_remote)
    check_master "$remote"
    git -C "$REPO_ROOT" fetch --quiet --tags "$remote"

    for ((i = 0; i < ${#positional[@]}; i += 2)); do
        check_release "${positional[i]}" "${positional[i + 1]}"
    done
    local tag
    # From the first edit to the commit, any exit leaves edited files.
    trap 'echo "==> stopped before the commit. To restore the files:" \
        "git -C $REPO_ROOT checkout -- backend frontend-rs"' EXIT
    for tag in "${TAGS[@]}"; do bump_component "$tag"; done
    if [[ " ${TAGS[*]} " == *" aurcache-cli-v"* ]]; then
        prepare_cli_publish
    fi
    refresh_lock "$BACKEND/Cargo.toml"
    # The frontend is a workspace of its own, with path dependencies on the
    # libraries.
    refresh_lock "$REPO_ROOT/frontend-rs/Cargo.toml"
    commit_and_tag
    trap - EXIT
    git -C "$REPO_ROOT" show --stat --format='%h %s' HEAD

    check_publish
    if ((!push)); then
        echo "==> not pushed: the commit and ${TAGS[*]} are local only."
        if ((${#PUBLISH[@]})); then
            echo "    It would publish to crates.io: ${PUBLISH[*]}"
        fi
        print_undo
        exit 0
    fi
    push_release "$remote"
    publish_crates
    print_aur
}

main "$@"
