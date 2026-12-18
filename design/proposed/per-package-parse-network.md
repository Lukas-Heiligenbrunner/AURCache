# Network access for one package's parse

Status: **Proposed** · Last updated: 2026-12-18

The server parses a PKGBUILD by sourcing it, confined by `aurcache-sandbox`
and denied TCP. A few PKGBUILDs compute their version at top level
(`pkgver=$(curl -s https://api.github.com/…)`, `git ls-remote`) and parse to
nothing without the network. The only way to let them through is
`parse_network`, which is one value for the whole server: turning it on for
one package turns it on for every PKGBUILD that the server ever sources,
including the ones of sources that are only being previewed.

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
  that it refreshes. The patched archive keeps the pristine's top-level
  directory (`snapshot.rs:1065`), even when only the patched parse names the
  pkgbase.
- **A `Skip` or `MergePatches` restore writes the dump's package settings
  anyway.** `write_rows_txn` records the id of every row that exists
  (`restore.rs:785`, `:798`), and `write_settings` (`restore.rs:1017`)
  writes the dump's package values for every recorded id, against its own
  comment. A `MergePatches` row keeps its own source, so those values were
  given for another one. An `Overwrite` restore writes only the values that
  the dump carries, so the row keeps its others.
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
   which the add stores as the package's own value. A new source is parsed
   with it. An add that finds the source already tracked parses nothing of
   the request's, and stores the value only when the request's patch is the
   package's. Absent, a new package inherits.
   `aurcli pkg add --parse-network allow|deny` and a three-way choice in the
   add wizard send it.
4. Every parse for a tracked package resolves the setting with the package's
   id. `SnapshotStore` is told whose parse it is running, rather than reading
   the server-wide value on its own. A write of a package's value resyncs its
   dependencies.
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
   overwrites, and an `Overwrite` drops the old `parse_network` unless the
   dump carries one.
10. Once roles exist, only administrators set the value, or change the
    patch of a package that allows the network.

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

A package's access can change the dependencies that its PKGBUILD declares:
one can add a dependency only when it is online. A write of a package's
value is therefore followed by `package_resync_dependencies`
(`package/update.rs:255`), as a patch edit is, whether it comes from the
package's settings routes (`aurcache-api/src/settings.rs:222`, `:284`) or
from an add (see "Add time"). A change of the server-wide value reaches a
package that inherits it at the package's next update, which resyncs its
graph (`update.rs:319`).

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
  whatever the package: a pinned read never touches the database, which also
  removes the per-lookup read described below for a pinned server.
- **`SettingSource`** (`aurcache-common/src/settings.rs:9`) gains no variant.
  A pinned value reports `Env`, whose meaning ("forced by an environment
  variable") becomes exact for this setting. A value from
  `PARSE_NETWORK_DEFAULT` reports `Default`: it is the default in effect. A
  worker reports its `_DEFAULT` as `EffectiveSource::EnvDefault`
  (`aurcache-common/src/worker_config.rs:190`), but a new `SettingSource`
  variant would fail to deserialize in every client released before it.
- **Writes while pinned** are stored and not in effect, as a stored server
  value is under a set variable. Removing the pin brings them back.
- **Frontend.** The Settings page and the package config screen already lock
  a row whose source is `Env` (`frontend-rs/src/screens/settings.rs:397`,
  `:584`; `screens/package/config.rs:179`), so both toggles show locked under
  a pin with no new logic. For a pinning setting, `EnvHelp`
  (`frontend-rs/src/screens/settings.rs:310`), the hover text that every row
  has, names both variables: `$PARSE_NETWORK` pins, `$PARSE_NETWORK_DEFAULT`
  sets the default. `EnvNote` (`settings.rs:330`) and the package field's note
  say "pinned by `$PARSE_NETWORK`; rename it to `$PARSE_NETWORK_DEFAULT` to
  manage it here". The wizard shows its choice locked when the server-wide
  entry's source is `Env`.
- **Declarations and docs.** Settings' variables are declared by their
  metadata, not in `server_env::ALL`. `declared()`
  (`aurcache-common/tests/server_env.rs:34`) chains each pin's `default_env`
  beside its `env_name`, and `keys_and_env_names_are_unique`
  (`aurcache-common/src/settings.rs:473`) covers it too.
  `environment-variables.md` gets a `PARSE_NETWORK_DEFAULT` row, and the
  `PARSE_NETWORK` row says that it pins.
- **Existing deployments** need nothing. No package value exists before this
  change, and `PARSE_NETWORK` already outranks the Settings page, so a
  deployment that sets it keeps that value for every package's own parse.
  Under `PARSE_NETWORK=true`, two parses lose the network: previews, and a
  patched source's pristine (see "The cache"). Such a deployment also gives
  up the per-package value, and the note above names the rename that gets
  it. No shipped compose file or package sets the variable.

The other server settings keep their single variable; they could adopt the
same convention later, as a separate change.

### Telling the store whose parse it is

The bare `network: bool` that runs from `SnapshotStore` down to
`Bridge::from_env` (`pkgbuild.rs:220`) becomes an enum, and the store's
fetching methods take the scope to resolve it in:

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
    /// A source being added, with the value that its request carries.
    Requested(NetworkAccess),
}
```

The pin outranks `Package` and `Server`. A `Requested` value is used as it
is, with one check: the store refuses `Requested(Allow)` under
`PARSE_NETWORK=false` with an error. The add refuses such a request before it
reaches the store (see "Add time"); the store's check makes the pin hold for
every caller. `Requested(Deny)` stays usable under `PARSE_NETWORK=true`: a
parse without the network is never less safe, and the file methods parse
with it (see "The cache").

The setting itself stays a boolean (`true`/`false` stored and in the
environment); `NetworkAccess` is what a resolved value is called once it
leaves the settings code.

`SnapshotStore::parse_network` (`snapshot.rs:275`) takes a `ParseScope` and
calls `settings::get(db, key::PARSE_NETWORK, pkg_id)`. `sourceinfo`,
`pkgbuild`, `archive_bytes`, `source_metadata`, `sourceinfo_and_metadata`
and `refresh` each gain the argument. The file methods (`list_files`,
`read_file`, `read_file_with_patch_status`) take no scope. Every other call
site listed above that has a `packages::Model` passes
`ParseScope::Package(pkg.id)`; `pkg_deps` (`package/source_facts.rs:23`)
forwards it. Planned dependencies pass `ParseScope::Server`, and an add
passes what "Add time" says.

A preview therefore never gets the network: it only lists and reads files.
It runs before the user has chosen anything, so on a permissive server it
would otherwise source, with the network, the very PKGBUILD that the user is
about to add with `deny`. This holds under `PARSE_NETWORK=true` as well.

The value is needed for every lookup of an entry whose PKGBUILD ran, success
or failure, to compare it with the entry (see "The cache"). That is one query
of `settings` per such lookup; it reads the server's row and the package's
together. The cost falls on every patched package and every source
without a usable `.SRCINFO`; an entry that a `.SRCINFO` answered still needs
no read. `refresh` already reads the setting on every call. A pinned server
and a `Requested` scope skip the read.

### The cache

`SourceSnapshot` (`snapshot.rs:49`) gains `sourced: Option<NetworkAccess>`:
the access that the bridge ran with, or `None` when a `.SRCINFO` answered and
the PKGBUILD never ran. It replaces `ParseFailure::had_network`
(`snapshot.rs:71`). A snapshot serves an access when `sourced` is `None` or
equal to it; that is `is_valid_for` (`snapshot.rs:88`), taking a
`NetworkAccess` and applied to successes too. An entry serves a lookup when
it holds the lookup's patch and its active snapshot serves the lookup's
access.

Successes need the tag once a value can differ between packages. A success
parsed with the network must not serve a package that denies it. A preview's
success, parsed without the network, must not serve a package that allows
it: a PKGBUILD can fall back to a wrong version when it cannot connect.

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
files: a patched archive is packaged under the pkgbase that the patched
parse resolved, since a container build looks for the directory of that
name (`aurcache-build-agent/src/layout.rs:106`).

- `get_or_fetch` (`snapshot.rs:661`) loses its `is_ok()` fast path
  (`snapshot.rs:677`). That path serves any cached success without reading
  the setting. Only one case still skips the read: an unpatched lookup of an
  unpatched entry that a `.SRCINFO` answered, which serves every access.
  Otherwise the scope's value is resolved, at the cost described above, and
  an entry that serves the lookup is returned. A lookup with a patch reuses
  the files of any cached entry and parses the patched PKGBUILD. A lookup
  without a patch reuses a patched entry's pristine when that snapshot
  serves its access. Anything else is checked out and parsed again, and the
  entry replaced.
- `refresh` (`snapshot.rs:629`) applies the patch that it is given, the
  refreshing package's, instead of the one that the entry holds, which may
  be another package's or an add's. It checks out the source and parses the
  pristine on every call, as it does today, without the network when a patch
  is set. It replaces the entry when the commit moved, when the entry does
  not serve the lookup, or when its active snapshot was sourced with
  `Allow`: such a PKGBUILD computes its version from the network, which can
  change without a commit. Keeping that fresh parse costs nothing for an
  unpatched source, and one more parse of the patched PKGBUILD for a patched
  one. A git package is refreshed at every version check, so it follows the
  version that its PKGBUILD computes; an AUR package keeps following the
  AUR's version.
- `get_or_fetch_any` (`snapshot.rs:721`), behind the file methods, returns
  any cached entry: listing and reading files never needs a parse. A miss is
  parsed as `Requested(Deny)`, so neither a preview nor a patched package's
  source editor sources the upstream PKGBUILD with the network.

A value that changes, for a package or for the server, therefore takes effect
at the next lookup of each affected source, and only for sources whose
PKGBUILD was actually run. No write path invalidates anything, and a restore
needs no hook beyond writing the right values (see "Dumps").

### Add time

`AddPackage` (`aurcache-common/src/api/package.rs:7`) gains

```rust
/// The network access of this source's PKGBUILD while the server parses it,
/// stored as the package's `parse_network`. Absent, nothing is stored, and
/// a new package inherits the server's value.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub parse_network: Option<NetworkAccess>,
```

Three states, because both directions are needed: `allow` for the one
PKGBUILD that needs the network on a server that denies it, `deny` for a
source that should not get it on a server whose default (Settings page or
`PARSE_NETWORK_DEFAULT`) allows it. A `deny` that could only be set after the
add would come too late: the add is the first parse.

- **A new source.** `add_package` (`aurcache-api/src/package.rs:274`) passes
  the field to `package_add` (`package/add.rs:289`), which hands
  `ParseScope::Requested(access)` to `resolve_srcinfo_to_spec` (`add.rs:163`)
  for the requested source only, and `ParseScope::Server` without the field.
  `PlannedPackage` (`add.rs:70`) carries the value for the requested
  package, and `persist_plan` (`add.rs:511`) writes it as `true` or `false`
  through `settings::write` in its transaction. The package's first version
  check then resolves the same access from its own row, which matches the
  entry that the add cached.
- **A tracked source.** Before it parses, `add_resolved_source`
  (`add.rs:350`), which a single and a bulk add share, looks for tracked rows
  with the request's `source_data`. An AUR source names its pkgbase by then
  (`resolve_source_pkgbase`, `add.rs:318`), so a git row that declares the
  same pkgbase does not match. When exactly one row matches, nothing of the
  request's is parsed. Otherwise the source is parsed, and a parse that
  names a tracked pkgbase finds that row by pkgbase alone (`package_exists`,
  `add.rs:137`). Either way, the add takes the already-tracked path
  (`finalize_package_add`, `add.rs:206`): it marks the row directly
  requested and refreshes its metadata, under the row's own value and patch.
  Without the field, the request's patch is ignored there, as it is today.
- **Storing on a tracked row.** With the field, that path stores the value
  only when the row's source and patch are the request's. The request's
  patch is diffed from its patched files against the pristine
  (`build_patch_from_files`, `add.rs:150`), which only reads files. The
  value is stored before the metadata refresh, which then runs under it, and
  the dependencies are resynced after it (see "Scope and precedence").
  Otherwise the add is refused with a 400 and changes nothing. The error
  says whether the row has another source or another patch, and points to
  `PATCH /package/<pkgbase>/settings/parse_network`, which sets a tracked
  package's value.
- **Under a pin.** A request whose value contradicts `PARSE_NETWORK` is
  refused with a 400 that names the variable, before anything is fetched or
  parsed. Ignored, an `allow` would fail later with the cause one step
  removed, and a `deny` would be sourced with the network. A value that
  agrees with the pin is stored, and takes effect if the pin goes. A
  settings write under a pin is stored and not in effect; an add is
  stricter, because it acts on the value at once.
- **Batches.** `AddPackages` does not gain the field. Targeting is shared
  across a batch, and one value for a whole batch is the server-wide setting
  under another name. A source that fails in a batch reports why, and is
  added on its own.
- **CLI.** `aurcli pkg add --parse-network allow|deny` (`AddPackageArgs`,
  `aurcache-cli/src/cli.rs:624`), a clap value enum over `NetworkAccess`. One
  flag with a value maps onto the field as it is, and leaving it out is
  visibly "inherit"; a `--parse-network`/`--no-parse-network` pair needs a
  conflict rule and reads as if the negative were the default. The flag sends
  the single-package request, as `--patch` does
  (`aurcache-cli/src/packages.rs:150-158`), and is refused with more than one
  package.
- **Error text.** `explain_network_need` (`pkgbuild.rs:324`) only knows
  that the parse had no network. Its text is cached with a failure, which
  serves every scope of the same access, and a patched parse's failure is
  returned uncached (`snapshot.rs:1062`). The diagnosis becomes a typed error
  that names the command, on both paths, and `ParseFailure` records it for a
  pristine. The way out is added where the context is known:
  - "set the package's `parse_network`": the store, for `Package`;
  - "add it with `allow`": the store for `Requested`, and the add for the
    requested source under `Server`; a bulk add also says to add the source
    on its own;
  - "add the dependency first, on its own, with `allow`", naming it: the
    dependency planner, since the dependent's flag does not reach it.
- **Compatibility.** The field only travels in a request. An older server
  ignores it, since `AddPackage` does not deny unknown fields: an `allow`
  fails as the add does today, and a `deny` is not honoured. The CLI does not
  check the server's release first, since version strings are never compared
  (`aurcache-common/src/version.rs:9`). No response carries `NetworkAccess`:
  settings responses keep `parse_network` as a boolean entry.
- **Dumps.** A dump carries package values for `parse_network`. A restore
  writes package values only to rows that it imported or overwrote:
  `write_settings` takes each row's outcome. A `Skip` row keeps its own
  values, and so does a `MergePatches` row, which also keeps its own source,
  so a dump's `allow` never lands on a source that it was not given for.
  This holds for every package setting. An `Overwrite` gives the row the
  dump's source, so it also deletes the package's `parse_network` value when
  the dump carries none: an `allow` given for the old source must not pass to
  the new one. An older server restores the server-wide value and drops the
  package values, since it writes a package value only for a package-scoped
  setting (`write_settings`, `restore.rs:1024`). `DUMP_SCHEMA_VERSION`
  (`aurcache-common/src/api/dump.rs:22`) does not change for it: a bump
  would refuse every such restore, not only the ones that carry the value.
- **Scope of the field.** It is about the network during the server's parse
  and nothing else. A later design for per-package grants at build time
  (`sandbox-attempt-awareness.md`, section 6) may fold it into a broader
  structure.

### Dependencies

Every path that plans a dependency parses it under `ParseScope::Server`,
whatever the request said: the add (`plan_dependency_recursive`,
`add.rs:363`), an update's graph resync, which a restore's third pass also
runs (`insert_dependency`, `update.rs:655`), and a replacement
(`add_dependency`, `replace.rs:478`). The request's value is given for a
PKGBUILD that the user is looking at; the dependencies are found by walking
the graph, and the user has seen none of them.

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
source, not the package. Two rows share a git source only when its pkgbase
changed between two adds (a rename upstream, or a patch that renames it); AUR
rows do not share one. If the two disagree on the setting or on the patch,
the entry is rebuilt whenever the other package was the last to use it,
which is slow and correct.

### Trust, UI and the activity log

There are no roles today: whoever can sign in can already change the
server-wide value, so the package value is open to the same people. Once
roles exist, only administrators set `parse_network`: server-wide, for a
package, and through an add request, which is refused for a member when it
carries `parse_network` at all. The parse runs on the server host, so this
is a decision about the server. On a permissive server, every source that a
member adds is therefore parsed with the network, since only an
administrator can send `deny`.

A patch is code that runs under the package's value. Once roles exist,
changing the patch of a package whose value resolves to `allow` also needs
an administrator, on both routes that set one:
`PUT /package/<pkgbase>/source/file` (`aurcache-api/src/package.rs:439`) and
`PATCH /package/<pkgbase>` (`:309`). Both parse the new patch under the
package's scope (`edit_package`, `package/update.rs:499`), so a member could
otherwise add a top-level `curl` to an allowed package. Until roles exist,
`PARSE_NETWORK=false` is the control that no signed-in user can lift.

In the scopes of `design/proposed/api-tokens.md`, the package value, an add
request that carries the field and a patch change of an allowed package need
`settings:write`, as the server-wide value does, and not only
`packages:write`. This amends that doc, which puts package settings under
`packages:write`.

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
  "Deny". It is offered when the wizard adds a single source, queued or
  typed, as the editor is (`single_source`, `package_add.rs:755`). The first
  is selected, and names the value that the server-wide entry of
  `GET /settings` resolves to, so the user sees what inheriting means today.
  The help text of "Allow" states what `allow` grants, as described above. A
  source with "Allow" or "Deny" is sent through `POST /package`
  (`frontend-rs/src/progress.rs:555`), as a source with edits already is.
  Under a pin the choice is shown locked on the pinned value.
- **Settings page**: the description of the server-wide toggle
  (`frontend-rs/src/screens/settings.rs:128`) says that it is the default for
  every package.
- **Activity log**: a change on the config screen already records
  `SettingChanged { key, pkg }` (`aurcache-api/src/settings.rs:237`). An add
  that stores a value, `allow` or `deny`, emits the same event beside
  `PackageAdded`, by the same user. No new event.

### Docs

Each doc changes in the step that changes what it describes:

- **The order of a value** (step 4): the resolution order and the
  `PARSE_NETWORK` row of `docs/docs/Configuration/environment-variables.md`,
  with a new `PARSE_NETWORK_DEFAULT` row, the precedence line in `AGENTS.md`,
  the doc of `SettingSource` (`aurcache-common/src/settings.rs:5`) and the
  header of `aurcache-utils/src/settings/mod.rs`.
- **The package value** (step 5): `docs/docs/Configuration/package-parsing.md`
  describes it in place of "a global setting today", says that previews and
  a patched source's pristine parse without the network even under
  `PARSE_NETWORK=true`, and limits its note that a source that did parse is
  not parsed again to a source that a `.SRCINFO` answered.
- **The add flag** (step 6): the same page, and the CLI's help.

`design/proposed/sandbox-attempt-awareness.md` already calls `parse_network`
the per-package escape hatch, which this makes true.

## Plan

Each step is one pull request that builds and tests alone. Steps 1 to 3 fix
defects that exist today, and do not depend on the rest.

1. **Restore writes package values only to rows that it imports or
   overwrites.** `write_settings` takes each row's outcome and writes no
   package value for a `Skip` or a `MergePatches` row. Both are bugs for
   every package setting already: a skipped row loses its own values, and a
   merged row, which keeps its own source, takes values that were given for
   the dump's. Fixing it first keeps a later restore from turning a local
   `deny` into a dump's `allow`. Tests: a `Skip` restore, and a
   `MergePatches` restore that adopts a patch, each keep the package's own
   values.
2. **`refresh` applies the package's own patch.** It takes the patch of the
   package that it refreshes, and replaces an entry that holds another one.
   Today it reapplies the entry's patch, so when two packages share a source,
   a patch of one that no longer applies fails the other's update. Test: two
   packages on one source with different patches each refresh to their own.
3. **A safe fallback directory.** `fallback_pkgbase` takes one plain path
   component, and a patched archive is packaged under the pkgbase that its
   parse resolved. Tests: a PKGBUILD that fails to parse, with
   `pkgname=${_repo##*/}` or `pkgname=..`, still takes its patch; the
   patched archive's directory is the pkgbase that the patched parse names.
4. **Pin and default in the environment.** `EnvRole`, `resolve` and
   `env_decides` for a pinning setting, `PARSE_NETWORK_DEFAULT` declared, the
   startup warning, `EnvHelp` and `EnvNote` on the Settings page, and the
   docs on the order. The setting is still global here, so `PARSE_NETWORK`
   behaves as it does today and only the default variable is new.
   `scripts/test-frontend.sh:280` asserts that the row names
   `$PARSE_NETWORK`, which still holds, and gains a check for
   `$PARSE_NETWORK_DEFAULT`. Tests: the pin and the default around a stored
   server value for the key, the pin winning when both are set, and the
   order of an `EnvRole::ServerValue` setting unchanged.
5. **Package scope and the store.** `Scope::Package`, `NetworkAccess`,
   `ParseScope`, `sourced` on the snapshot in place of
   `ParseFailure::had_network`, the lookup rules in `get_or_fetch`, `refresh`
   parsing `Allow` entries again, the pristine of a patched entry parsed
   without the network, the dependency resync after a package's value is
   written or reset, the `Overwrite` restore dropping the old value, and
   every call site passing its package. A tracked package can then be
   allowed through `PATCH /package/<pkgbase>/settings/parse_network`. Under
   `PARSE_NETWORK=true`, previews and patched pristines lose the network
   from this step, and `package-parsing.md` says so. Tests: a package value
   under and without the pin; `Requested(Allow)` refused under
   `PARSE_NETWORK=false`; an entry cached without the network is parsed
   again for a package that allows it, a success cached with the network is
   parsed again for a package that denies it, and a `.SRCINFO`-backed entry
   is served without reading the setting; a preview does not poison a
   tracked package's entry; a patched package that allows the network has
   its pristine parsed without it; a refresh by a package that allows the
   network parses again with the commit unchanged; writing a package's value
   resyncs its dependencies; an `Overwrite` restore without the value drops
   it. The existing tests on a changed server-wide value keep passing.
6. **Add request.** `AddPackage::parse_network`, the lookup of a tracked row
   of the same source before the parse, the value written in `persist_plan`
   or on a tracked row of the same source and patch, followed by the
   resync, the refusals, the `SettingChanged` event,
   `aurcli pkg add --parse-network allow|deny`, the error text with its way
   out. Tests in `aurcache-utils/tests/add.rs`: the requested source is
   parsed with the request's value in both directions, its dependencies are
   not, and the stored row matches; an add with the field that finds the
   package tracked with the same source and patch stores the value before
   its metadata refresh; one that finds another source, or another patch,
   is refused and changes nothing, including an AUR add whose pkgbase a git
   row tracks; adding a tracked package again without the field, with or
   without patched files, parses nothing of the request's, so neither a
   member's patch nor a patched package's pristine runs with the network;
   a dependency that needs the network fails with a message that names it.
7. **Frontend.** The config-screen toggle, the wizard choice, the Settings
   page wording. Screenshots in the pull request.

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
- An add finds a tracked package before the parse only by its exact source.
  A git source that differs from the tracked row's (another URL, ref or
  subfolder) is parsed under the server-wide value, since only the parse
  names its pkgbase. On a permissive server, a denied package's PKGBUILD is
  then sourced once with the network and the result discarded. On a strict
  server, a package that needs `allow` fails with the parse error when it is
  added again, instead of being found tracked.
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
  parses its patched PKGBUILD once more.
- A lookup of an entry whose PKGBUILD ran costs a query of `settings`, cache
  hit or not.

## Alternatives

- **A plain `parse_network: bool` on the add request.** One fewer type, and
  `true` covers the common case. It cannot say `deny` on a server whose
  default allows the network, and the add is the first parse, so a value set
  afterwards is too late. Not chosen.
- **A general capability set for the parse** (`grants: [network, …]`). Leaves
  room for more. The parse profile has one thing that can safely be granted,
  TCP: writes, or reads of the server's state, would defeat the sandbox, so
  the set would have one valid member for good, and it cannot express `deny`
  without a second list. Build-time grants are a different question, with
  their own design. Not chosen.
- **A one-off allowance on the add, with nothing stored.** Smallest change:
  the request field and nothing else. The add succeeds and the first version
  check fails, so the package stops tracking its upstream. Not chosen.
- **Retry after failure as the only add-time path** (the error offers "allow
  the network for this source and retry"). Needs the failure to carry a
  machine-readable kind, where today the hint is a text heuristic over the
  PKGBUILD's top level, and it needs the same request field underneath; a
  script using the CLI cannot answer a prompt. Worth adding to the wizard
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
  keys per source for a case that needs a renamed pkgbase to occur. Not
  chosen.
- **Keep one variable, with the usual `Package -> Env -> Global` order.** No
  change to `resolve`. The environment then cannot say "never", and the
  package screen's lock on an `Env` value would hide a toggle that the API
  accepts. Not chosen.
- **Parse on a worker.** A networked parse would run where builds already
  run with the network, and the server would never source a PKGBUILD that
  can connect out. It needs a new job kind, so the next worker protocol, and
  makes the add and the version check wait on a worker. Too large for this
  problem; the package setting would remain the switch if it is done later.
- **Patch the PKGBUILD instead** (hard-code `pkgver` in a patch). Works today
  with no change, and gives up the version that the PKGBUILD computes: the
  package no longer follows its upstream.
