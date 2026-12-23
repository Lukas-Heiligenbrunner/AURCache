//! The list columns, each a type that reads and writes its own encoding.
//!
//! Several columns are joined strings rather than richer types, and they do
//! not agree on the delimiter: the package columns use `;`, the worker columns
//! `,`, and some hold JSON. Each has a type here, so a value can only be read the way it was
//! written -- a dump once split the worker columns on `;`, and restored a
//! hand-edited worker as one unknown architecture -- and nothing else splits or
//! joins them.

use pacman_mirrors::platforms::Platform;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};

/// The entries of a delimited string, trimmed, with empties dropped: an empty
/// column is no entries, not one empty entry, and a stray space is not part of
/// a name.
fn split(value: &str, delimiter: char) -> impl Iterator<Item = &str> {
    value
        .split(delimiter)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
}

/// `packages.platforms`: what a package is built for, `;`-joined, sorted and
/// without repeats -- so the same set always stores, and compares, the same
/// way whatever order it was asked for in.
#[derive(Clone, Debug, Default, PartialEq, Eq, sea_orm::DeriveValueType)]
#[sea_orm(value_type = "String")]
pub struct Platforms(Vec<Platform>);

impl Platforms {
    #[must_use]
    pub fn new(platforms: impl IntoIterator<Item = Platform>) -> Self {
        let mut platforms: Vec<Platform> = platforms.into_iter().collect();
        platforms.sort_by_key(Platform::as_str);
        platforms.dedup();
        Self(platforms)
    }

    #[must_use]
    pub fn as_slice(&self) -> &[Platform] {
        &self.0
    }

    #[must_use]
    pub fn contains(&self, platform: Platform) -> bool {
        self.0.contains(&platform)
    }

    /// The names, as the API sends them.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.0.iter().map(ToString::to_string).collect()
    }
}

impl fmt::Display for Platforms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.0.iter().map(Platform::as_str).collect();
        f.write_str(&names.join(";"))
    }
}

/// Unknown names are dropped, with a warning: names are checked where they
/// come in, so one here was written by a version that knew a platform this
/// one does not, and failing the row would make the package unreadable.
impl FromStr for Platforms {
    type Err = Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(split(value, ';').filter_map(|name| {
            name.parse()
                .map_err(|_| tracing::warn!("{}", unknown_platform(name)))
                .ok()
        })))
    }
}

/// The warning for a stored platform `name` that this server does not know.
///
/// The value does not say which package it is for, and nothing that reads it
/// can show the platform, so the warning gives the fix that needs no name.
fn unknown_platform(name: &str) -> String {
    format!(
        "A package is stored with the platform {name:?}, which a newer server wrote. This server \
         does not know that platform, and does not build the package for it. To build for it, \
         upgrade the server. If not, this warning is harmless."
    )
}

/// A list of names stored joined by `$joiner` and split on `$delimiter`, in
/// the order given, each trimmed and blanks dropped.
macro_rules! delimited_list {
    ($(#[$doc:meta])* $name:ident, $delimiter:literal, $joiner:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, Default, PartialEq, Eq, sea_orm::DeriveValueType)]
        #[sea_orm(value_type = "String")]
        pub struct $name(Vec<String>);

        impl $name {
            #[must_use]
            pub fn new(entries: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
                Self(
                    entries
                        .into_iter()
                        .map(|entry| entry.as_ref().trim().to_string())
                        .filter(|entry| !entry.is_empty())
                        .collect(),
                )
            }

            #[must_use]
            pub fn as_slice(&self) -> &[String] {
                &self.0
            }

            #[must_use]
            pub fn into_vec(self) -> Vec<String> {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0.join($joiner))
            }
        }

        impl FromStr for $name {
            type Err = Infallible;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Ok(Self::new(split(value, $delimiter)))
            }
        }
    };
}

delimited_list!(
    /// `packages.build_flags`: makepkg flags, `;`-joined.
    BuildFlags,
    ';',
    ";"
);

delimited_list!(
    /// The worker columns -- `arches`, `package_affinity` -- `,`-joined.
    WorkerList,
    ',',
    ","
);

delimited_list!(
    /// `packages.source_licenses`: what `.SRCINFO` lists, joined with `, ` as
    /// the package page shows it.
    Licenses,
    ',',
    ", "
);

/// A JSON-array column -- `packages.split_packages` and `packages.provides`.
///
/// Read best-effort: these columns are derived from a PKGBUILD and rewritten
/// on the next resolve, so a value that does not parse costs its names until
/// then, with a warning, rather than the whole row.
#[derive(Clone, Debug, Default, PartialEq, Eq, sea_orm::DeriveValueType)]
#[sea_orm(value_type = "String")]
pub struct JsonList(Vec<String>);

impl JsonList {
    #[must_use]
    pub fn new(entries: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self(entries.into_iter().map(Into::into).collect())
    }

    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    /// The entries of a nullable column: none for `NULL`.
    #[must_use]
    pub fn entries(list: Option<&Self>) -> &[String] {
        list.map_or(&[], Self::as_slice)
    }
}

impl fmt::Display for JsonList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&serde_json::to_string(&self.0).map_err(|_| fmt::Error)?)
    }
}

impl FromStr for JsonList {
    type Err = Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(serde_json::from_str(value).unwrap_or_else(|e| {
            tracing::warn!("{}", unreadable_list(value, &e));
            Vec::new()
        })))
    }
}

/// The warning for the stored [`JsonList`] `value`, which is not a JSON list
/// because of `error`. The value does not say which package it is for, but
/// the names in it usually do.
fn unreadable_list(value: &str, error: &serde_json::Error) -> String {
    format!(
        "The stored split packages or provides of a package cannot be read: {error}. The value \
         is {value:?}, and its names show the package. The server reads the list as empty \
         until an update of the package writes it again. To write it now, update or rebuild \
         the package."
    )
}

/// `builds.vcs_sources`: what a build's VCS sources were at, a JSON object of
/// `source_url -> commit`.
///
/// Read best-effort like [`JsonList`]: a stored value nobody can parse is not
/// evidence of anything, so it reads as nothing recorded, with a warning.
#[derive(Clone, Debug, Default, PartialEq, Eq, sea_orm::DeriveValueType)]
#[sea_orm(value_type = "String")]
pub struct VcsCommits(BTreeMap<String, String>);

impl VcsCommits {
    #[must_use]
    pub fn new(commits: BTreeMap<String, String>) -> Self {
        Self(commits)
    }

    #[must_use]
    pub fn into_map(self) -> BTreeMap<String, String> {
        self.0
    }
}

impl fmt::Display for VcsCommits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&serde_json::to_string(&self.0).map_err(|_| fmt::Error)?)
    }
}

impl FromStr for VcsCommits {
    type Err = Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self(serde_json::from_str(value).unwrap_or_else(|_| {
            // Every load of the build row reads the column, so only the first
            // is a warning.
            if UNREADABLE_COMMITS_SEEN.swap(true, Ordering::Relaxed) {
                tracing::debug!("{UNREADABLE_COMMITS}");
            } else {
                tracing::warn!("{UNREADABLE_COMMITS}");
            }
            BTreeMap::new()
        })))
    }
}

/// The warning for stored [`VcsCommits`] that are not a JSON object. It does
/// not show the value, because a source URL can hold a token.
const UNREADABLE_COMMITS: &str = "A build has stored VCS commits (builds.vcs_sources) that are \
     not a JSON object of source URLs and commits. The server reads them as unknown. If it is \
     the newest successful build of its package, the VCS check of the package compares against \
     the commits that the check saw last, until the package builds again. If not, this is \
     harmless. Nothing needs to be done. The server logs this again only at debug level.";

/// Whether the server logged [`UNREADABLE_COMMITS`] as a warning already.
static UNREADABLE_COMMITS_SEEN: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
mod tests {
    use super::*;
    use Platform::{Aarch64, Armv7h, X86_64};

    #[test]
    fn an_empty_column_means_no_entries() {
        assert!("".parse::<BuildFlags>().unwrap().as_slice().is_empty());
        assert_eq!(
            "a;;b ".parse::<BuildFlags>().unwrap().as_slice(),
            ["a", "b"]
        );
        assert_eq!(
            "a, b ,c".parse::<WorkerList>().unwrap().as_slice(),
            ["a", "b", "c"]
        );
    }

    /// The JSON columns store exactly what `serde_json` writes, and read back
    /// unreadable as nothing.
    #[test]
    fn a_json_column_reads_back_as_it_was_written() {
        let list = JsonList::new(["a", "b"]);
        assert_eq!(list.to_string(), r#"["a","b"]"#);
        assert_eq!(list.to_string().parse::<JsonList>().unwrap(), list);
        assert!("nope".parse::<JsonList>().unwrap().as_slice().is_empty());

        let commits = VcsCommits::new(BTreeMap::from([("u".to_string(), "c".to_string())]));
        assert_eq!(commits.to_string(), r#"{"u":"c"}"#);
        assert_eq!(commits.to_string().parse::<VcsCommits>().unwrap(), commits);
        assert!("nope".parse::<VcsCommits>().unwrap().into_map().is_empty());
    }

    #[test]
    fn a_list_reads_back_as_it_was_written() {
        let flags = BuildFlags::new(["--noconfirm", "--nocolor"]);
        assert_eq!(flags.to_string(), "--noconfirm;--nocolor");
        assert_eq!(flags.to_string().parse::<BuildFlags>().unwrap(), flags);
        let arches = WorkerList::new(["x86_64", "aarch64"]);
        assert_eq!(arches.to_string(), "x86_64,aarch64");
        assert_eq!(arches.to_string().parse::<WorkerList>().unwrap(), arches);
    }

    /// The same set in any order -- or with repeats -- stores one way, so
    /// re-listing it never reads as a change, and a row written before that
    /// reads as the same set.
    #[test]
    fn platforms_are_stored_in_one_order() {
        assert_eq!(
            Platforms::new([Aarch64, X86_64]),
            Platforms::new([X86_64, Aarch64, X86_64])
        );
        assert_eq!(
            Platforms::new([Armv7h, Aarch64, X86_64, Aarch64]).to_string(),
            "aarch64;armv7h;x86_64"
        );
        assert_eq!(
            "x86_64;aarch64;x86_64".parse::<Platforms>().unwrap(),
            Platforms::new([X86_64, Aarch64])
        );
        assert_eq!(
            "x86_64;sparc".parse::<Platforms>().unwrap(),
            Platforms::new([X86_64]),
            "an unknown name is dropped, not the row"
        );
    }

    #[test]
    fn a_stored_value_that_cannot_be_read_says_how_to_fix_it() {
        assert_eq!(
            unknown_platform("riscv64"),
            "A package is stored with the platform \"riscv64\", which a newer server wrote. \
             This server does not know that platform, and does not build the package for it. To \
             build for it, upgrade the server. If not, this warning is harmless."
        );
        let list = r#"["foo-bin", "foo-doc""#;
        let error = serde_json::from_str::<Vec<String>>(list).unwrap_err();
        assert_eq!(
            unreadable_list(list, &error),
            "The stored split packages or provides of a package cannot be read: EOF while \
             parsing a list at line 1 column 21. The value is \"[\\\"foo-bin\\\", \\\"foo-doc\\\"\", \
             and its names show the package. The server reads the list as empty until an update \
             of the package writes it again. To write it now, update or rebuild the package."
        );
    }
}
