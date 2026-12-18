# Network access for one package's parse

Status: **Proposed** · Last updated: 2026-12-18

The server parses a PKGBUILD by sourcing it, confined by `aurcache-sandbox`
and denied TCP. A few PKGBUILDs compute their version at top level
(`pkgver=$(curl -s https://api.github.com/…)`, `git ls-remote`) and parse to
nothing without the network. The only way to let them through is
`parse_network`, which is one value for the whole server: turning it on for
one package turns it on for every PKGBUILD that the server ever sources,
including sources that are only being previewed.

A server-wide value serves neither of the two ways to run an instance:

- **Strict, with exceptions.** The default denies the network, and the few
  packages that need it are allowed one by one.
- **Permissive, with exceptions.** The default allows it
  (`PARSE_NETWORK_DEFAULT=true`, or the Settings page), and a few packages
  that are known to be risky are denied.

This doc proposes making `parse_network` a setting that a package can
override in either direction, with the server-wide value as the default, and
letting an add request carry the value for the source that it adds.

File and line references are to `upstream/master` at `dce553f0`.

---

## Where things stand

- **The setting is global.** `Setting::ParseNetwork` has `Scope::Global`
  (`aurcache-common/src/settings.rs:258`), so `settings::write` refuses a
  package value for it, and `SnapshotStore::parse_network`
  (`aurcache-utils/src/snapshot.rs:275`) reads it with no package.
- **Only some sources are sourced at all.** `checkout_and_parse`
  (`snapshot.rs:861`) reads a checked-in `.SRCINFO` first, as a regular file
  only (`read_checkout_file`, `snapshot.rs:947`). The PKGBUILD runs for a
  source whose `.SRCINFO` is missing, unreadable or does not parse, and for
  every patched package (`apply_patch_to_archive`, `snapshot.rs:1022`). An
  unpatched AUR package almost never runs it, which matters for dependencies
  below.
- **Parses happen with and without a package row.** Without one: the add of
  the requested source and of each AUR dependency that it pulls in
  (`package/add.rs:357`, `:385`), a bulk add (`package/bulk_add.rs:130`), and
  the add wizard's preview routes (`aurcache-api/src/package.rs:494`, `:515`).
  With one: the version check
  (`aurcache-scheduler/src/update_version_check.rs:168`, `:176`, `:239`), an
  update or an edit (`package/update.rs:277`, `:310`, `:319`, `:328`, `:510`),
  a replacement, which reads the dependent's declared names
  (`package/replace.rs:177`), the metadata refresh
  (`package/metadata.rs:165`), a restore (`restore.rs:1070`), a job's
  description (`job_descriptor.rs:47`, `:52`) and its source archive
  (`aurcache-api/src/worker.rs:457`), and the source editor's routes
  (`package.rs:390`, `:425`, `:455`).
- **The cache holds one entry per source, and only a failure is tagged.** A
  failed parse records whether it had the network
  (`ParseFailure::had_network`, `snapshot.rs:71`). `is_valid_for`
  (`snapshot.rs:88`, `:154`) treats a failure under the other value as a
  miss. A success records nothing and serves either value, so `get_or_fetch`
  reads the setting only on a miss, a cached failure or an entry under
  another patch (`snapshot.rs:677`).
- **`refresh` parses every time and keeps the entry.** It checks the source
  out and parses it on every call (`snapshot.rs:638`), but replaces the
  entry only when the commit moved or the entry is a failure under the other
  value (`:642`). A git package's version that its PKGBUILD computes from the
  network therefore only changes with a commit. An AUR package takes its
  version from the AUR (`update_version_check.rs:157`).
- **A patched entry's two parses share one value.** The pristine is parsed
  at checkout and the patch is applied on top, both with the same value
  (`build_cache_entry`, `snapshot.rs:1074`). `refresh` reapplies whichever
  patch the entry holds (`snapshot.rs:646`), not the patch of the package
  that it refreshes.
- **A job's archive is rooted at a parsed name.** Its top-level directory is
  the parsed pkgbase (`snapshot.rs:926`), or the pristine's for a patched
  entry (`:1067`). A container build looks for the directory of the name
  that the job carries (`aurcache-build-agent/src/layout.rs:106`), which is
  the row's (`job_descriptor.rs:93`). The two differ when a git source is
  renamed upstream, since the row keeps its name, when a patch renames the
  pkgbase, and when the pristine's parse fails.
- **A patch edit records no names.** `edit_package` (`package/update.rs:499`)
  re-plans the edges but leaves `split_packages` and `provides` to the next
  update (`update.rs:333`). When a patch adds a split package, a build that
  is already queued is refused at publish (`expected_pkgnames`,
  `publish.rs:719`).
- **A `Skip` or `MergePatches` restore writes the dump's package settings
  anyway.** `write_rows_txn` records the id of every row that exists
  (`restore.rs:785`, `:798`), and `write_settings` (`restore.rs:1017`)
  writes the dump's package values for every recorded id, although its
  comment says that a skipped row is left alone. A `MergePatches` row keeps
  its own source, so those values were given for another one. An `Overwrite`
  restore writes only the values that the dump carries, so the row keeps its
  others.
- **The Settings page has the server-wide toggle**
  (`frontend-rs/src/screens/settings.rs:125`). A value set in the environment
  locks it.
- **The server image has `curl` and no `git`**
  (`docker/server.Dockerfile:89`), so it cannot parse a PKGBUILD that runs
  `git ls-remote`, with the network or without.

## Proposal

1. `parse_network` becomes `Scope::Package`. The server-wide value stays, as
   the default for packages that set nothing and as the value for sources
   that are added without a value of their own.
2. Its environment follows the worker settings' convention
   (`design/implemented/worker-configuration.md`): `PARSE_NETWORK` pins the
   value for the server and every package, and `PARSE_NETWORK_DEFAULT` sets a
   default that the Settings page and a package can override. A value
   resolves `Pin -> Package -> Global -> Environment default -> Default`.
3. `POST /package` takes an optional `parse_network`, `allow` or `deny`,
   which the add stores as the new package's own value. Absent, the package
   inherits. The request is parsed under its value, or the server's without
   one. A re-add without patched files parses nothing when exactly one
   tracked package without a patch has the same source, and an add with the
   field that ends at a tracked package is refused.
   `aurcli pkg add --parse-network allow|deny` and a three-way choice in the
   add wizard send it.
4. Every parse for a tracked package resolves the setting with the package's
   id. `SnapshotStore` is told whose parse it is running, rather than reading
   the server-wide value on its own. A write of a package's value goes
   through `edit_package`, as a patch edit does, and re-plans the package's
   dependencies and names under the new value.
5. A cached snapshot records the network access that its PKGBUILD was sourced
   with, success or failure, and a lookup is only served by a snapshot that
   matches its own. This generalizes the tag that a failed parse carries.
6. A patched source's pristine is parsed without the network, and `refresh`
   applies the refreshing package's own patch. The network only goes to the
   PKGBUILD that the allowing package builds.
7. `refresh` parses an entry again whenever its PKGBUILD ran with the
   network, so an allowed git package follows a version that it computes.
8. Dependencies do not inherit the request's value, on any path that plans
   them.
9. A restore writes package values only to rows that it imports or
   overwrites, and an `Overwrite` drops a local `allow` unless the dump
   carries a value.
10. Once roles exist, only administrators set or reset the value, or change
    the patch of a package whose own value is `allow`.

## Details

### Scope and precedence

`Setting::ParseNetwork`'s `scope` changes to `Scope::Package`
(`aurcache-common/src/settings.rs:262`). `write`
(`aurcache-utils/src/settings/mod.rs:291`) already branches on the scope, the
per-package routes in `aurcache-api/src/settings.rs` accept the key from then
on, a package's rows are deleted with it, and dumps carry them.

A value resolves, highest first:

1. `PARSE_NETWORK`, the pin;
2. the value set for the package;
3. the value set for the server on the Settings page;
4. `PARSE_NETWORK_DEFAULT`;
5. the built-in default, off.

| `PARSE_NETWORK` | Package value | Server-wide (Settings page, else `PARSE_NETWORK_DEFAULT`) | The package's parse |
|---|---|---|---|
| `false` | any | any | no network |
| `true` | any | any | network |
| unset | `true` | any | network |
| unset | `false` | any | no network |
| unset | none | on | network |
| unset | none | off or unset | no network |

`PARSE_NETWORK=false` is the deployment's "never": no package value, add
request or Settings page change gives a parse the network.

A package's access can change the dependencies and names that its PKGBUILD
declares. A write or a reset of a package's value
(`aurcache-api/src/settings.rs:221`, `:283`) therefore goes through
`edit_package` (`package/update.rs:499`), with the package's own value as
one more field of the edit beside the patch, platforms and flags:

- **The parse.** The edit parses under the value that the package will have:
  `resolve` over the stored values with the new package value in place of the
  old, the pin still first, with the result passed as `ParseScope::Fixed`.
  `Package(id)` would resolve the old value, and `Fixed` of the new value
  alone would ignore the pin.
- **The commit.** In its transaction, the edit checks that the patch,
  platforms, flags and the package's stored `parse_network` are still those
  that it read (`update.rs:527`), so a patch edit and a value write cannot
  commit edges parsed under the wrong access. It then commits the value, the
  names that the parse found, the edges and the pending builds' state
  together. The names are those that `record_source_names`
  (`source_facts.rs:47`) writes; it takes the edit's transaction instead of
  opening its own. A patch edit records them too. New dependencies' first
  builds are queued after the commit (`update_unbuilt`, `update.rs:810`), and
  dropped ones collected (`collect_dropped`).
- **A failed parse.** A `deny` must always be writable. When a value
  write's parse fails, or another package builds one of the names that it
  found, the edit commits the value alone and leaves the graph as it is; a
  patch edit fails on either, as an update does. The settings route answers
  200 with a body that carries the error as a warning, which older clients
  ignore. `Client::patch_setting` and `reset_setting` return it, the config
  screen shows it beside the toggle, and `aurcli raw` prints it.

A change of the server-wide value reaches a package that inherits it at the
package's next update, which resyncs its graph (`update.rs:319`).

### The environment: a pin and a default

Server settings have one variable each, which sits between the package value
and the stored server value (`resolve`, `settings/mod.rs:158`). For
`parse_network` that order would let any package override the deployment's
`PARSE_NETWORK=false`. The setting therefore takes the two-variable
convention that worker settings use.

- **`SettingsMeta`** (`aurcache-common/src/settings.rs:63`) gains
  `env_role: EnvRole`: `EnvRole::ServerValue` (the variable stands for the
  server-wide value, below a package's) for every other setting, and
  `EnvRole::Pin { default_env: "PARSE_NETWORK_DEFAULT" }` for `ParseNetwork`.
  The default variable is a constant `&'static str`, so `declared()` can
  chain it as it does `env_name` (an `Option<&'static str>`), and a test
  checks that it is `env_name` with `_DEFAULT` appended.
- **`resolve`** checks a pinning setting's variable before the package value,
  and reads its default variable after the stored server value. The steps
  for `EnvRole::ServerValue` settings are unchanged.
- **Both set.** The pin wins, and the server warns at startup, as a worker
  does for its own settings.
- **`env_decides`** (`settings/mod.rs:86`) answers yes for a pinned setting
  whatever the package, so a pinned read never touches the database.
- **`SettingSource`** (`aurcache-common/src/settings.rs:9`) gains no variant.
  A pinned value reports `Env` ("forced by an environment variable"), and a
  value from `PARSE_NETWORK_DEFAULT` reports `Default`, the default in
  effect. A worker reports its `_DEFAULT` as `EffectiveSource::EnvDefault`
  (`aurcache-common/src/worker_config.rs:190`), but a new `SettingSource`
  variant would fail to deserialize in every client released before it.
- **Writes while pinned** are stored and not in effect, as a stored server
  value is under a set variable.
- **Frontend.** The Settings page and the package config screen already lock
  a row whose source is `Env` (`frontend-rs/src/screens/settings.rs:397`,
  `:584`; `screens/package/config.rs:179`), and the wizard's choice locks
  the same way. For a pinning setting, `EnvHelp` (`settings.rs:310`), every
  row's hover text, names both variables, and `EnvNote` (`settings.rs:330`)
  and the package field's note say "pinned by `$PARSE_NETWORK`; rename it to
  `$PARSE_NETWORK_DEFAULT` to manage it here".
- **Declarations.** Settings' variables are declared by their metadata, not
  in `server_env::ALL`. `declared()` (`aurcache-common/tests/server_env.rs:34`)
  chains each pin's `default_env` beside its `env_name`, and
  `keys_and_env_names_are_unique` (`aurcache-common/src/settings.rs:473`)
  covers it too.
- **Existing deployments** need nothing. `PARSE_NETWORK` already outranks
  the Settings page, so a deployment that sets it keeps that value for every
  package's own parse, and the note above names the rename that lets package
  values apply. No shipped compose file or package sets the variable.

The other server settings keep their single variable; they could adopt the
same convention later, as a separate change.

### Telling the store whose parse it is

The bare `network: bool` that runs from `SnapshotStore` down to
`Bridge::from_env` (`pkgbuild.rs:220`) becomes an enum, and the store's
fetching methods take the scope to resolve it in. The setting itself stays a
boolean, stored and in the environment.

```rust
/// Whether a PKGBUILD may open TCP connections while the server parses it.
/// In `aurcache-common`: the add request carries it too.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum NetworkAccess { Allow, Deny }

/// Whose value of `parse_network` a parse runs under.
pub enum ParseScope {
    /// A tracked package: its own value, then the server's.
    Package(i32),
    /// A source that is no package yet: the server's value.
    Server,
    /// A value that the caller fixes: an add request's, an edit's, or
    /// `Deny` for a parse that never gets the network.
    Fixed(NetworkAccess),
}
```

The pin outranks `Package` and `Server`. A `Fixed` value is used as it is,
with one check: the store refuses `Fixed(Allow)` under
`PARSE_NETWORK=false` with an error, so that the pin holds for every caller;
the add refuses such a request before it gets there (see "Add time").
`Fixed(Deny)` stays usable under `PARSE_NETWORK=true`: a parse without the
network is never less safe.

`SnapshotStore::parse_network` (`snapshot.rs:275`) takes a `ParseScope` and
calls `settings::get(db, key::PARSE_NETWORK, pkg_id)`. `sourceinfo`,
`pkgbuild`, `archive_bytes`, `source_metadata`, `sourceinfo_and_metadata`
and `refresh` each gain the argument. The file methods (`list_files`,
`read_file`, `read_file_with_patch_status`) take no scope. Every other call
site listed above that has a `packages::Model` passes
`ParseScope::Package(pkg.id)`; `pkg_deps` (`package/source_facts.rs:23`)
forwards it. Planned dependencies pass `ParseScope::Server`, an edit passes
what "Scope and precedence" says, and an add what "Add time" says.

Previews and a patched source's pristine never get the network, whatever
the pin, the Settings page or `PARSE_NETWORK_DEFAULT` say; "The cache" gives
the pristine's reason. A preview runs before the user has chosen anything:
on a permissive server it would otherwise source, with the network, the very
PKGBUILD that the user is about to add with `deny`. Neither loses anything
visible: a preview only lists and reads files, and a patched package's facts
come from its patched PKGBUILD, which keeps the package's value.

Every lookup of an entry whose PKGBUILD ran, success or failure, needs the
value to compare with the entry (see "The cache"): one query of `settings`,
which reads the server's row and the package's together. An entry that a
`.SRCINFO` answered needs no read, nor does a pinned server or a `Fixed`
scope. `refresh` already reads the setting on every call.

### The cache

`SourceSnapshot` (`snapshot.rs:49`) gains `sourced: Option<NetworkAccess>`:
the access that the bridge ran with, or `None` when a `.SRCINFO` answered and
the PKGBUILD never ran. It replaces `ParseFailure::had_network`
(`snapshot.rs:71`). A snapshot serves an access when `sourced` is `None` or
equal to it; that is `is_valid_for` (`snapshot.rs:88`), taking a
`NetworkAccess` and applied to successes too. An entry serves a lookup when
it holds the lookup's patch and its active snapshot serves the lookup's
access.

Successes need the tag once a value can differ between packages: a success
parsed with the network must not serve a package that denies it, and a
preview's success must not serve a package that allows it, since a PKGBUILD
can fall back to a wrong version when it cannot connect.

A patched entry never sources its pristine with the network: its top level
may be the very code that the patch replaces, and the patched parse needs
only the pristine's files. A patched lookup that checks the source out
parses the pristine without the network, whatever the scope. One that reuses
a cached entry's files keeps that snapshot, and its tag, as the pristine;
nothing runs. The patched PKGBUILD is parsed under the scope's value, so an
`allow` covers the PKGBUILD that the package builds and nothing else.
`CacheEntry::is_valid_for` (`snapshot.rs:154`) no longer checks both
snapshots: the active one decides.

When a parse fails, `fallback_pkgbase` (`snapshot.rs:991`) names the
archive's directory from the raw text of a `pkgbase=` or `pkgname=` line. A
value such as `${_repo##*/}` nests the archive, and a patch then finds no
PKGBUILD in it. Offline pristines make such failures common, so the fallback
takes the text only when it is one plain path component (no `/`, `$`,
parentheses or quotes, and neither `.` nor `..`), and the checkout
directory's name otherwise. That name only serves to read the pristine's
files. `archive_bytes`, whose only caller serves a job's source
(`aurcache-api/src/worker.rs:457`), takes the name that the job carries and
returns the archive rooted under it, repacked when the cached root differs.

- `get_or_fetch` (`snapshot.rs:661`) returns a cached entry that serves the
  lookup. Failing that, a lookup with a patch reuses the files of any cached
  entry and parses the patched PKGBUILD, and a lookup without a patch reuses
  a patched entry's pristine when that snapshot serves its access. Anything
  else is checked out and parsed again, and the entry replaced. The `is_ok()`
  fast path (`snapshot.rs:677`), which serves any cached success without
  reading the setting, goes: only an unpatched lookup of an unpatched entry
  that a `.SRCINFO` answered still skips the read.
- `refresh` (`snapshot.rs:629`) applies the patch that it is given, the
  refreshing package's, instead of the one that the entry holds, which may
  be another package's or an add's. It checks out the source and parses the
  pristine on every call, as it does today, without the network when a patch
  is set. It replaces the entry when the commit moved, when the entry does
  not serve the lookup, or when its active snapshot was sourced with
  `Allow`: such a PKGBUILD computes its version from the network, which can
  change without a commit. Keeping that fresh parse costs nothing for an
  unpatched source, and one more parse of the patched PKGBUILD for a patched
  one. When the patch does not apply to the fresh checkout, `refresh` still
  replaces the entry with an unpatched one of that checkout and returns the
  patch error, so the source editor shows the files that the patch has to
  be fixed against. A git package is refreshed at every version check, so
  it follows the version that its PKGBUILD computes; an AUR package keeps
  following the AUR's version.
- `get_or_fetch_any` (`snapshot.rs:721`), behind the file methods, returns
  any cached entry: listing and reading files never needs a parse. A miss is
  parsed as `Fixed(Deny)`.

A value that changes, for a package or for the server, therefore takes effect
at the next lookup of each affected source whose PKGBUILD ran. No write
invalidates the cache, and a restore needs no hook beyond writing the right
values (see "Dumps").

### Add time

`AddPackage` (`aurcache-common/src/api/package.rs:7`) gains

```rust
/// The network access of this source's PKGBUILD while the server parses it,
/// stored as the new package's `parse_network`. Absent, nothing is stored,
/// and the package inherits the server's value.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub parse_network: Option<NetworkAccess>,
```

Three states, because both directions are needed: `allow` for the one
PKGBUILD that needs the network on a server that denies it, `deny` for a
source that should not get it on a server whose default (Settings page or
`PARSE_NETWORK_DEFAULT`) allows it. A `deny` that could only be set after the
add would come too late: the add is the first parse.

- **A re-add.** `add_resolved_source` (`add.rs:350`), which a single and a
  bulk add share, first looks for tracked rows without a patch that have the
  request's `source_data`. An AUR source names its pkgbase by then
  (`resolve_source_pkgbase`, `add.rs:318`). When exactly one such row
  matches and the request carries no patched files, nothing of the
  request's is parsed, and the add goes to the already-tracked path. That
  includes a git source whose pkgbase was renamed upstream: the row already
  builds what it names. A patched row never matches, since its name can come
  from its patch: an add of `foo` must not end at `foo-custom`.
- **The parse.** Any other request is parsed as it is today
  (`resolve_srcinfo_to_spec`, `add.rs:163`), under
  `ParseScope::Fixed(access)` with the field and `ParseScope::Server`
  without, never under a tracked row's value.
- **A new package.** `PlannedPackage` (`add.rs:70`) carries the request's
  value for the requested package, and `persist_plan` (`add.rs:511`) writes
  it as `true` or `false` through `settings::write` in its transaction.
- **An already-tracked package.** A re-add, or a parse that names a tracked
  pkgbase (`package_exists`, `add.rs:137`), takes the already-tracked path
  (`finalize_package_add`, `add.rs:206`). It marks the row directly
  requested and calls `refresh_source_metadata` under the row's own value
  and patch; the request's patch is ignored, as it is today. A request that
  carries the field is refused there with a 400 that changes nothing and
  points to `PATCH /package/<pkgbase>/settings/parse_network`, which sets a
  tracked package's value. For a re-add, the refusal comes before anything
  is parsed.
- **Under a pin.** A request whose value contradicts `PARSE_NETWORK` is
  refused with a 400 that names the variable, before anything is fetched or
  parsed. If the server ignored it, an `allow` would fail later with the
  cause one step removed, and a `deny` would be sourced with the network. A
  settings write under the pin stores its value instead, because it decides
  no parse until the pin goes; an add's value decides the parse that the add
  runs at once. A value that agrees with the pin is stored.
- **Batches.** `AddPackages` does not gain the field. Targeting is shared
  across a batch, and one value for a whole batch is the server-wide setting
  under another name. A source that fails in a batch reports why, and is
  added on its own.
- **CLI.** `aurcli pkg add --parse-network allow|deny` (`AddPackageArgs`,
  `aurcache-cli/src/cli.rs:624`), a clap value enum over `NetworkAccess`:
  leaving it out is visibly "inherit", where a `--no-parse-network` flag
  would read as the default. The flag sends the single-package request, as
  `--patch` does (`aurcache-cli/src/packages.rs:150-158`), and is refused
  with more than one package.
- **Error text.** `explain_network_need` (`pkgbuild.rs:324`) runs in every
  parse, patched or not, and only knows that the parse had no network. Its
  text is cached with a failure, which serves every scope of the same
  access, so it names every way out: set the package's `parse_network`, or
  add the source with `allow`; a dependency is added on its own first.
- **Compatibility.** The field only travels in a request. An older server
  ignores it, since `AddPackage` does not deny unknown fields: an `allow`
  fails as the add does today, and a `deny` is not honoured. The CLI does not
  check the server's release first, since version strings are never compared
  (`aurcache-common/src/version.rs:9`). No response carries `NetworkAccess`:
  settings responses keep `parse_network` as a boolean entry.
- **Dumps.** A dump carries package values for `parse_network`. A restore
  writes package values, of every setting, only to rows that it imported or
  overwrote (`write_settings` takes each row's outcome). A `Skip` row keeps
  its own, and so does a `MergePatches` row, which keeps its own source too.
  An `Overwrite` gives the row the dump's source, so it also deletes a local
  `allow` when the dump carries no value: an `allow` given for the old
  source must not pass to the new one. A local `deny` stays, since dropping
  it would lift a restriction that nobody chose to lift. An older server
  restores the server-wide value and drops the package values
  (`write_settings`, `restore.rs:1024`). `DUMP_SCHEMA_VERSION`
  (`aurcache-common/src/api/dump.rs:22`) does not change: a bump would
  refuse every such restore, not only the ones that carry the value.
- **Scope of the field.** It is about the network during the server's parse
  and nothing else. A later design for per-package grants at build time
  (`sandbox-attempt-awareness.md`, section 6) may fold it into a broader
  structure.

### Dependencies

Every path that plans a dependency parses it under `ParseScope::Server`,
whatever the request said: the add (`plan_dependency_recursive`,
`add.rs:363`); an update's graph resync, which a restore's third pass also
runs, and an edit's re-plan, both through `insert_dependency`
(`update.rs:655`); and a replacement (`add_dependency`, `replace.rs:478`).
The request's value is given for a PKGBUILD that the user is looking at; the
dependencies are found by walking the graph, and the user has seen none of
them.

This costs little. A dependency is always an AUR source, and the AUR requires
a `.SRCINFO`, so its PKGBUILD only runs when that `.SRCINFO` does not parse.
For the dependency that still needs the network, the add fails with that
dependency's parse error. The way through is to add the dependency first, on
its own, with `allow`: the plan then finds it tracked (`package_exists`,
`add.rs:137`) and does not parse it. Added that way, it is directly
requested, so it is not removed with its dependent.

On a permissive server, the dependencies of a denied package are parsed with
the network: `deny` is a judgement about one PKGBUILD, not about what it
depends on. A dependency that is itself known to be risky is added first,
with `deny`, in the same way.

### Two packages on one source

`SourceData::cache_key` (`aurcache-common/src/source.rs:244`) identifies the
source, not the package. Two rows share a source when an add's patched files
rename the pkgbase, on a git or an AUR source; when a git source is added
again after an upstream rename, which a database can already hold and an add
with patched files still does; when an AUR dependency is planned while a
patched rename of its source is tracked; and when a restore imports such
rows. If two disagree on the setting or on the patch, the entry is rebuilt
whenever the other package was the last to use it, which is slow and
correct.

### Trust, UI and the activity log

There are no roles today: whoever can sign in can already change the
server-wide value, so the package value is open to the same people. Once
roles exist, only administrators set `parse_network`: server-wide, for a
package, and through an add request, which is refused for a member when it
carries the field at all. For a package, a reset needs the same as a write
(`PATCH` and `DELETE /package/<pkgbase>/settings/<key>`,
`aurcache-api/src/settings.rs:221`, `:283`), since it lifts a `deny` on a
permissive server. The parse runs on the server host, so this is a decision
about the server. On a permissive server, every source that a member adds is
therefore parsed with the network, since only an administrator can send
`deny`.

A patch is code that runs under the package's value. Once roles exist,
changing the patch of a package whose own value is `allow` also needs an
administrator, on both routes that set one:
`PUT /package/<pkgbase>/source/file` (`aurcache-api/src/package.rs:439`) and
`PATCH /package/<pkgbase>` (`:309`). Both parse the new patch under the
package's value (`edit_package`, `package/update.rs:499`), so a member could
otherwise add a top-level `curl` to an allowed package. An `allow` that a
package inherits needs no such rule: a member gets the same network for any
source that they add. A `MergePatches` restore that adopts a dump's patch
also parses it under the package's value (`fill_source_facts`,
`restore.rs:1062`). Restoring is an administrator's action. Until roles
exist, `PARSE_NETWORK=false` is the control that no signed-in user can lift.

In the scopes of `design/proposed/api-tokens.md`, the package value, an add
request that carries the field and a patch change of a package whose own
value is `allow` need `settings:write`, as the server-wide value does, and
not only `packages:write`. This amends that doc, which puts package settings
under `packages:write`.

What `allow` grants should be stated where it is given: the PKGBUILD's top
level runs on the server host with that host's network position, at every
version check, and its content can change with any upstream commit. The
rest of the parse profile is unchanged (no server state, no secrets in the
environment, no writes, 60 s).

- **Package config screen** (`frontend-rs/src/screens/package/config.rs:115`):
  a toggle beside "Persist build dir", from the same component made generic
  over the boolean setting. It shows where the value comes from and offers
  Reset for a package override, which together are the same three states.
- **Add wizard** (`frontend-rs/src/screens/package_add.rs`): a three-way
  choice, "Network while parsing": "Server default (denied)", "Allow",
  "Deny", offered when the wizard adds a single source, queued or typed, as
  the editor is (`single_source`, `package_add.rs:755`). The first is
  selected, and names what the server-wide entry of `GET /settings` resolves
  to. The help text of "Allow" states what `allow` grants. A source with
  "Allow" or "Deny" is sent through `POST /package`
  (`frontend-rs/src/progress.rs:555`), as a source with edits already is.
- **Settings page**: the description of the server-wide toggle
  (`frontend-rs/src/screens/settings.rs:128`) says that it is the default for
  every package.
- **Activity log**: a change on the config screen already records
  `SettingChanged { key, pkg }` (`aurcache-api/src/settings.rs:237`). An add
  that stores a value on its new package emits the same event beside
  `PackageAdded`, by the same user. No new event.

### Docs

Each doc changes in the step that changes what it describes:

- **The order of a value** (step 4): the resolution order and the
  `PARSE_NETWORK` row of `docs/docs/Configuration/environment-variables.md`,
  with a new `PARSE_NETWORK_DEFAULT` row, the precedence line in `AGENTS.md`,
  the doc of `SettingSource` (`aurcache-common/src/settings.rs:5`) and the
  header of `aurcache-utils/src/settings/mod.rs`.
- **Tagged successes** (step 5): `docs/docs/Configuration/package-parsing.md`
  limits its note that a source that did parse is not parsed again when the
  setting changes (lines 75-77) to a source that a `.SRCINFO` answered.
- **The package value** (step 6): the same page describes it in place of "a
  global setting today", and says that previews and a patched source's
  pristine never get the network.
- **The add flag** (step 7): the same page, and the CLI's help.

`design/proposed/sandbox-attempt-awareness.md` already calls `parse_network`
the per-package escape hatch, which this makes true.

## Plan

Each step is one pull request that builds and tests alone. Steps 1 to 3 fix
defects that exist today, and do not depend on the rest.

1. **Restore writes package values only to rows that it imports or
   overwrites.** `write_settings` takes each row's outcome and writes no
   package value for a `Skip` or a `MergePatches` row. Both are bugs for
   every package setting already: a skipped row's values are overwritten for
   every key that the dump carries, and a merged row, which keeps its own
   source, takes values that were given for the dump's. Fixing it first
   keeps a later restore from turning a local `deny` into a dump's `allow`.
   Tests: a `Skip` restore, and a `MergePatches` restore that adopts a
   patch, each keep the package's own values.
2. **`refresh` applies the package's own patch.** It takes the patch of the
   package that it refreshes, and replaces an entry that holds another one.
   When that patch does not apply, it caches the fresh checkout unpatched and
   returns the error. Today it reapplies the entry's patch, so when two
   packages share a source, a patch of one that no longer applies fails the
   other's update. Tests: two packages on one source with different patches
   each refresh to their own; a patch that no longer applies leaves the
   editor reading the new commit's files.
3. **A safe fallback directory and the job's archive root.**
   `fallback_pkgbase` takes one plain path component, and `archive_bytes`
   roots a job's archive at the job's pkgbase. Tests: a PKGBUILD that fails
   to parse, with `pkgname=${_repo##*/}` or `pkgname=..`, still takes its
   patch; a patch that renames the pkgbase at the add, and a git source
   renamed upstream, each give the job an archive under the row's name.
4. **Pin and default in the environment.** `EnvRole`, `resolve` and
   `env_decides` for a pinning setting, `PARSE_NETWORK_DEFAULT` declared, the
   startup warning, `EnvHelp` and `EnvNote` on the Settings page, and the
   docs on the order. The setting is still global here, so `PARSE_NETWORK`
   behaves as it does today and only the default variable is new.
   `scripts/test-frontend.sh:280`, which asserts that the row names
   `$PARSE_NETWORK`, gains a check for `$PARSE_NETWORK_DEFAULT`. Tests: the
   pin and the default around a stored server value, the pin winning when
   both are set, and the order of an `EnvRole::ServerValue` setting
   unchanged. A screenshot of the new hover text and note in the pull
   request.
5. **The store's scope.** `NetworkAccess`, `ParseScope`, `sourced` on the
   snapshot in place of `ParseFailure::had_network`, the lookup rules in
   `get_or_fetch`, and every call site passing its package. `Package` still
   resolves the server-wide value and the file methods still parse a miss
   under it, so no parse changes its access. Tests: `Fixed(Allow)` refused
   under `PARSE_NETWORK=false`; a success cached under one access is parsed
   again for a lookup under the other; a `.SRCINFO`-backed entry is served
   without reading the setting. The existing tests on a changed server-wide
   value keep passing. `package-parsing.md` limits its note on a source that
   did parse.
6. **Package scope.** `Scope::Package`, a package's own value resolved for
   `Package`, previews and patched pristines parsed without the network,
   `refresh` parsing `Allow` entries again, the value as a field of
   `edit_package`, which records the names in its transaction for a patch edit
   too, the warning in the settings routes' response, and the `Overwrite`
   restore dropping a local `allow`. A tracked package can then be allowed
   through `PATCH /package/<pkgbase>/settings/parse_network`. Tests: a package
   value under and without the pin; a preview does not poison a tracked
   package's entry; a patched package that allows the network has its pristine
   parsed without it; a refresh by a package that allows the network parses
   again with the commit unchanged; a value that adds a dependency commits
   with its edge, and the dependency gets its first build; a value or a patch
   edit that adds a split package records its name with the edges; a value
   write that races a patch edit is refused; a `deny` whose parse fails is
   still written, and the response carries the error; an `Overwrite` restore
   without the value drops a local `allow` and keeps a `deny`.
7. **Add request.** `AddPackage::parse_network`, the re-add check before the
   parse, the request's scope, the value written in `persist_plan`, the
   refusals, the `SettingChanged` event,
   `aurcli pkg add --parse-network allow|deny`, and the hint. Tests in
   `aurcache-utils/tests/add.rs`: the requested source is parsed with the
   request's value in both directions, its dependencies are not, and the
   stored row matches; a re-add of an unpatched package's exact source
   without patched files parses nothing, so a strict server re-adds a
   package that allows the network and a permissive server does not source
   one that denies it; an unpatched add of a source whose only row is a
   patched rename adds a new row; a re-add with patched files is parsed
   under the server's value, not the row's `allow`; patched files that
   rename the pkgbase add a second row; an add with the field that finds the
   package tracked, before or after the parse, is refused and changes
   nothing; a dependency that needs the network fails with the hint.
8. **Frontend.** The config-screen toggle with the write's warning, the
   wizard choice, the Settings page wording. Screenshots in the pull
   request.

## Known limitations

- An `allow` is for a source, not for a reviewed revision: an upstream
  commit can change what the PKGBUILD fetches or runs, and the next version
  check runs it.
- The server image has no `git`, so `allow` does not help a PKGBUILD that
  runs `git ls-remote` there. A native install uses whatever the host has.
- Denying TCP is Landlock's doing and needs Linux 6.7. On a kernel without
  it, every parse can already connect, and the setting changes nothing.
- A dependency that needs the network has to be added by hand first, and is
  then directly requested: it stays when its dependent is removed.
- A batch cannot set the value for one of its sources.
- Only a re-add of an unpatched package's exact source, without patched
  files, skips the parse. A git source that differs from the tracked row's
  (another URL, ref or subfolder), the source of a patched package, or a
  request with patched files, is parsed under the request's value or the
  server's. On a permissive server, a denied package's PKGBUILD reached that
  way is then sourced once with the network. On a strict server, such a
  re-add of a package that needs `allow` fails with the parse error, instead
  of finding it tracked.
- A re-add of a git source that was renamed upstream finds the unpatched
  row of the old name, which already builds it, rather than adding the new
  name.
- A change of the server-wide value, or of the environment, reaches the
  dependencies of a package that inherits it only at that package's next
  update.
- An older server ignores the field, so a `deny` sent to it, by the CLI or
  another client, is not honoured, and nothing says so.
- A dump restored on an older server loses the package values and keeps the
  server-wide one, so a denied package on a permissive server gets the
  network there.
- A changed value costs each affected source one fetch and parse at its next
  lookup; two packages that share a source and disagree pay it on every
  alternation. Each refresh of a patched package that allows the network
  parses its patched PKGBUILD once more, and a lookup of an entry whose
  PKGBUILD ran costs a query of `settings`, cache hit or not.

## Alternatives

- **A plain `parse_network: bool` on the add request.** One fewer type, and
  `true` covers the common case. It cannot say `deny` on a server whose
  default allows the network, and the add is the first parse, so a value set
  afterwards is too late. Not chosen.
- **A general capability set for the parse** (`grants: [network, …]`). Leaves
  room for more, but TCP is the one thing that the parse profile can safely
  grant: writes, or reads of the server's state, would defeat the sandbox.
  It cannot express `deny` without a second list. Build-time grants are a
  different question, with their own design. Not chosen.
- **A one-off allowance on the add, with nothing stored.** Smallest change:
  the request field and nothing else. The add succeeds and the first version
  check fails, so the package stops tracking its upstream. Not chosen.
- **Store the field on a package that the add finds tracked.** Saves a
  request, but needs the request matched to the row, patch included, and a
  patch rebuilt from patched files differs from the row's after any upstream
  commit. The settings route does the job. Not chosen.
- **Retry after failure as the only add-time path** (the error offers "allow
  the network for this source and retry"). Needs a machine-readable failure
  kind where the hint is a text heuristic, and the same request field
  underneath; a script cannot answer a prompt. Worth adding to the wizard
  later, on top of the field.
- **A server-wide allowlist of sources** (a list setting of pkgbases or URL
  patterns). Works before a row exists and covers dependencies without an add
  field. Costs a list-valued setting with its own editor, and a second
  mechanism beside package settings: its entries outlive the packages that
  they were added for, and the wizard cannot offer it where the failure
  shows. Not chosen.
- **A field on `SourceData`.** The choice would travel with the source and
  enter the cache key for free. But `SourceData` is the source's identity
  (duplicate checks, labels, checkout directories, dumps), and a policy
  inside it turns a settings change into a change of source. Not chosen.
- **Dependencies inherit the request's value.** One line in the plan. It
  would run PKGBUILDs that nobody chose with the network, for a case that the
  AUR's `.SRCINFO` requirement makes rare. Not chosen.
- **Tag failures only.** Keeps the `is_ok()` fast path, so a cached success
  needs no read of the settings. A package that denies the network would
  then be served a success that was parsed with it, and one that allows it a
  success that a preview parsed without it. Not chosen.
- **Drop a source's entry when its package's value is written**, instead of
  tagging. Less code in the store. Wrong after a restart: a preview can cache
  a parse without the network before the version check reaches a package
  that allows it, and only a tag says so. Whichever of two packages on one
  source parses first would also decide for both. Not chosen.
- **One cache entry per source and value.** Removes the alternation for two
  packages that disagree. Every lookup, removal and refresh then handles two
  keys per source, for the rare case of two packages on one source. Not
  chosen.
- **Keep one variable, with the usual `Package -> Env -> Global` order.** No
  change to `resolve`. The environment then cannot say "never", and the
  package screen's lock on an `Env` value would hide a toggle that the API
  accepts. Not chosen.
- **Parse on a worker.** The server would never source a PKGBUILD that can
  connect out. It needs a new job kind, so the next worker protocol, and
  makes the add and the version check wait on a worker. Too large for this
  problem; the package setting would remain the switch if it is done later.
- **Patch the PKGBUILD instead** (hard-code `pkgver` in a patch). Works today
  with no change, and gives up the version that the PKGBUILD computes: the
  package no longer follows its upstream.
