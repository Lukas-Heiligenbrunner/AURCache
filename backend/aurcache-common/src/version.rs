//! The version string binaries report.
//!
//! Every binary reports its own crate release, plus the commit when the build
//! is not exactly that release: `0.6.0` for a release, `0.6.0+g8afa04a` for a
//! development build, `.dirty` appended when the tree had uncommitted changes.
//! The commit is what tells two builds of one release apart — which, for a
//! build server, is the point of reporting a version at all.
//!
//! Components are released on their own, each with a tag
//! `<component>-v<version>` (`aurcache-worker-v0.6.1`), and one commit can
//! carry the tags of several components. A build is a release only when its
//! own component's tag, at its own version, is on the commit. A server built
//! from a commit tagged only for a worker release is not a server release.
//!
//! No parsing is done on these strings anywhere: a release and a development
//! build of it are different answers to "what is running", not values to
//! compare, so workers and servers only ever display them.

/// A component that reports a version, released with its own tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Server,
    /// The chroot worker, and the demo worker, which is released with it.
    Worker,
    WorkerDocker,
    WorkerKube,
}

impl Component {
    /// The name in the component's release tags, `<name>-v<version>`.
    pub fn tag_name(self) -> &'static str {
        match self {
            Self::Server => "aurcache-server",
            Self::Worker => "aurcache-worker",
            Self::WorkerDocker => "aurcache-worker-docker",
            Self::WorkerKube => "aurcache-worker-kube",
        }
    }
}

/// The version for a binary to report: its crate release, plus the commit
/// when the build is not exactly that release.
///
/// `crate_version` is the caller's own `env!("CARGO_PKG_VERSION")`: each
/// binary reports its own release line.
pub fn full_version(component: Component, crate_version: &str) -> String {
    let tags: Vec<&str> = option_env!("AURCACHE_GIT_TAGS")
        .unwrap_or("")
        .split_ascii_whitespace()
        .collect();
    let commit = Commit {
        sha: option_env!("AURCACHE_GIT_SHA").unwrap_or(""),
        tags: &tags,
        is_dirty: option_env!("AURCACHE_GIT_DIRTY").unwrap_or("") == "1",
    };
    assemble_version(component, crate_version, &commit)
}

/// What is known of the commit that a binary was built from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Commit<'a> {
    /// The short commit hash. Empty when the build had no git information.
    sha: &'a str,
    /// Every tag on the commit.
    tags: &'a [&'a str],
    /// Whether the tree had uncommitted changes.
    is_dirty: bool,
}

/// Assemble a reported version from its parts.
///
/// The component's own release tag (`<component>-v<crate_version>`, on this
/// commit) or no git information at all (a crates.io or tag-tarball build)
/// reports the bare release: such artifacts are releases by construction.
/// Anything else names the commit as build metadata, so a development or
/// snapshot build can never be mistaken for the release it will become.
pub(crate) fn assemble_version(
    component: Component,
    crate_version: &str,
    commit: &Commit,
) -> String {
    let is_release = commit.tags.iter().any(|tag| {
        tag.strip_prefix(component.tag_name())
            .and_then(|rest| rest.strip_prefix("-v"))
            == Some(crate_version)
    });
    if is_release || commit.sha.is_empty() {
        return crate_version.to_string();
    }
    let mut version = format!("{crate_version}+g{}", commit.sha);
    if commit.is_dirty {
        version.push_str(".dirty");
    }
    version
}

#[cfg(test)]
mod tests {
    use super::{Commit, Component, assemble_version, full_version};

    /// The version that `component` at `crate_version` reports, built from a
    /// clean tree at a commit that carries `tags`.
    fn tagged(component: Component, crate_version: &str, tags: &[&str]) -> String {
        let commit = Commit {
            sha: "8afa04a",
            tags,
            is_dirty: false,
        };
        assemble_version(component, crate_version, &commit)
    }

    /// A build tagged for its own component at its own version reports the
    /// bare release, even from a dirty tree: the tag marks it as a release.
    #[test]
    fn its_own_release_tag_reports_the_bare_release() {
        let tags = ["aurcache-worker-v0.6.1"];
        assert_eq!(tagged(Component::Worker, "0.6.1", &tags), "0.6.1");
        let dirty = Commit {
            sha: "8afa04a",
            tags: &tags,
            is_dirty: true,
        };
        assert_eq!(
            assemble_version(Component::Worker, "0.6.1", &dirty),
            "0.6.1"
        );
    }

    /// Only the component's own tag at its own version counts. A component
    /// name that starts with another's, a bare `v*` tag from before
    /// per-component releases, or another version does not.
    #[test]
    fn other_tags_do_not_count() {
        for tag in [
            "aurcache-server-v0.6.1",
            "aurcache-worker-docker-v0.6.1",
            "v0.6.1",
            "aurcache-worker-v0.6.0",
            "aurcache-worker-v0.6.10",
        ] {
            assert_eq!(
                tagged(Component::Worker, "0.6.1", &[tag]),
                "0.6.1+g8afa04a",
                "{tag}"
            );
        }
    }

    /// One commit can release several components: each finds its own tag.
    #[test]
    fn several_tags_on_one_commit() {
        let tags = [
            "aurcache-server-v0.7.0",
            "aurcache-worker-v0.6.1",
            "nightly",
        ];
        assert_eq!(tagged(Component::Server, "0.7.0", &tags), "0.7.0");
        assert_eq!(tagged(Component::Worker, "0.6.1", &tags), "0.6.1");
        assert_eq!(
            tagged(Component::WorkerKube, "0.6.1", &tags),
            "0.6.1+g8afa04a"
        );
    }

    /// A development build names its commit, so two builds of one release
    /// tell apart, and a dirty tree says so.
    #[test]
    fn past_a_release_the_commit_is_named() {
        assert_eq!(tagged(Component::Server, "0.6.0", &[]), "0.6.0+g8afa04a");
        let dirty = Commit {
            sha: "8afa04a",
            tags: &[],
            is_dirty: true,
        };
        assert_eq!(
            assemble_version(Component::Server, "0.6.0", &dirty),
            "0.6.0+g8afa04a.dirty"
        );
    }

    /// No git information (a crates.io or tag-tarball build) reports the
    /// bare release: there is no commit to name.
    #[test]
    fn without_git_there_is_only_the_release() {
        let commit = Commit {
            sha: "",
            tags: &[],
            is_dirty: false,
        };
        assert_eq!(
            assemble_version(Component::Server, "0.6.0", &commit),
            "0.6.0"
        );
    }

    /// The plumbing holds whatever the checkout says: the reported version
    /// is always the given release, with at most a commit appended.
    #[test]
    fn the_reported_version_is_the_given_release() {
        let release = env!("CARGO_PKG_VERSION");
        let version = full_version(Component::Server, release);
        assert!(
            version == release || version.starts_with(&format!("{release}+g")),
            "{version}"
        );
    }
}
