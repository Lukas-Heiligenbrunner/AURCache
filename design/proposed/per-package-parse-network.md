# Network access for one package's parse

Status: **Proposed** · Last updated: 2026-12-18

The server parses a PKGBUILD by sourcing it. `aurcache-sandbox` confines
the parse and denies it TCP. A few PKGBUILDs compute their version at top
level (`pkgver=$(curl -s https://api.github.com/…)`, `git ls-remote`).
Without the network, these PKGBUILDs parse to nothing.

The only way to allow them is `parse_network`, which is one value for the
whole server. If the server enables it for one package, it also enables it for
every PKGBUILD that the server ever sources. This includes sources that the
server only previews.

A server-wide value serves neither of the two ways to run an instance:

- **Strict, with exceptions.** The default denies the network. Each of the
  few packages that need it gets an exception that allows it.
- **Permissive, with exceptions.** The default allows it
  (`PARSE_NETWORK_DEFAULT=true`, or the Settings page). Each of the few
  packages that the administrator considers risky gets an exception that
  denies it.

This doc proposes two changes. First, `parse_network` becomes a setting that
a package can override in either direction, with the server-wide value as the
default. Second, an add request can carry the value for the source that it
adds.

File and line references use `upstream/master` at `dce553f0`.

---

## Where things stand

- **The setting is global.** `Setting::ParseNetwork` has `Scope::Global`
  (`aurcache-common/src/settings.rs:258`), so `settings::write` refuses a
  package value for it. `SnapshotStore::parse_network`
  (`aurcache-utils/src/snapshot.rs:275`) reads it with no package.
- **The PKGBUILD runs for only some sources.** `checkout_and_parse`
  (`snapshot.rs:861`) reads a checked-in `.SRCINFO` first, and only as a
  regular file (`read_checkout_file`, `snapshot.rs:947`). The PKGBUILD runs
  for a source whose `.SRCINFO` is missing, unreadable or does not parse. It
  also runs for every patched package (`apply_patch_to_archive`,
  `snapshot.rs:1022`). For an unpatched AUR package, it almost never runs.
  This fact matters for the dependencies below.
- **Parses happen with and without a package row.** These parses have no
  package row:
  - the add of the requested source and of each AUR dependency that it plans
    (`package/add.rs:357`, `:385`)
  - a bulk add (`package/bulk_add.rs:130`)
  - the preview routes of the add wizard
    (`aurcache-api/src/package.rs:494`, `:515`)

  These parses have a package row:
  - the version check
    (`aurcache-scheduler/src/update_version_check.rs:168`, `:176`, `:239`)
  - an update or an edit
    (`package/update.rs:277`, `:310`, `:319`, `:328`, `:510`)
  - a replacement, which reads the declared names of the dependent
    (`package/replace.rs:177`)
  - the metadata refresh (`package/metadata.rs:165`)
  - a restore (`restore.rs:1070`)
  - the description of a job (`job_descriptor.rs:47`, `:52`) and its source
    archive (`aurcache-api/src/worker.rs:457`)
  - the routes of the source editor (`package.rs:390`, `:425`, `:455`)
- **The cache holds one entry for each source and tags only failures.** A
  failed parse records whether it had the network
  (`ParseFailure::had_network`, `snapshot.rs:71`). `is_valid_for`
  (`snapshot.rs:88`, `:154`) treats a failure under the other value as a
  miss. A success records nothing and serves either value. Thus
  `get_or_fetch` reads the setting only on a miss, a cached failure or an
  entry under another patch (`snapshot.rs:677`).
- **`refresh` parses every time and keeps the entry.** It checks the source
  out and parses it on every call (`snapshot.rs:638`). But it replaces the
  entry only when the commit moved or the entry is a failure under the other
  value (`:642`). Thus, when a git package's PKGBUILD computes its version
  from the network, that version changes only with a commit. An AUR package
  takes its version from the AUR (`update_version_check.rs:157`).
- **A patched entry's two parses share one value.** The server parses the
  pristine at checkout and applies the patch on top. The two parses use the
  same value (`build_cache_entry`, `snapshot.rs:1074`). `refresh` reapplies
  the patch that the entry holds (`snapshot.rs:646`), not the patch of the
  package that it refreshes.
- **A job's archive has a parsed name at its root.** That name is the parsed
  pkgbase (`snapshot.rs:926`), or the pristine's for a patched entry
  (`:1067`). A container build looks for a directory with the job's name
  (`aurcache-build-agent/src/layout.rs:106`), and that name is the row's
  name (`job_descriptor.rs:93`). The two names differ when upstream renames
  a git source, because the row keeps its name. They also differ when a
  patch renames the pkgbase, and when the pristine's parse fails.
- **A patch edit records no names.** `edit_package` (`package/update.rs:499`)
  re-plans the edges. But it leaves `split_packages` and `provides` to the
  next update (`update.rs:333`). When a patch adds a split package, publish
  refuses a build that is already in the queue (`expected_pkgnames`,
  `publish.rs:719`).
- **A `Skip` or `MergePatches` restore writes the dump's package settings
  anyway.** `write_rows_txn` records the id of every row that exists
  (`restore.rs:785`, `:798`). `write_settings` (`restore.rs:1017`) writes the
  dump's package values for every recorded id. This contradicts the comment of
  `write_settings`, which says that the function leaves a skipped row alone. A
  `MergePatches` row keeps its own source, so those values belong to another
  source. An `Overwrite` restore writes only the values that the dump carries,
  so the row keeps its other values.
- **The Settings page has the server-wide toggle**
  (`frontend-rs/src/screens/settings.rs:125`). A value in the environment
  locks it.
- **The server image has `curl` and no `git`**
  (`docker/server.Dockerfile:89`). Thus it cannot parse a PKGBUILD that runs
  `git ls-remote`, with or without the network.

## Proposal

1. `parse_network` becomes `Scope::Package`. The server-wide value stays. It
   is the default for packages that set nothing. It is also the value for an
   added source that has no value of its own.
2. Its environment variables follow the convention of the worker settings
   (`design/implemented/worker-configuration.md`). `PARSE_NETWORK` pins the
   value for the server and every package. `PARSE_NETWORK_DEFAULT` sets a
   default that the Settings page and a package can override. A value
   resolves `Pin -> Package -> Global -> Environment default -> Default`.
3. `POST /package` takes an optional `parse_network`, `allow` or `deny`,
   which the add stores as the new package's own value. Without the field,
   the package inherits. The server parses the request under its value, or
   under the server-wide value without one. A re-add without patched files
   does not parse the request when exactly one tracked package without a
   patch has the same source. The server refuses an add that carries the
   field and ends at a tracked package. `aurcli pkg add --parse-network
   allow|deny` and a three-way choice in the add wizard send the field.
4. A lookup of a tracked package's parsed facts runs under the package's
   value. An edit fixes the value that the package will have. The caller
   tells `SnapshotStore` whose parse the store runs, so the store does not
   read the server-wide value on its own. When the package's row no longer
   holds the source and the patch that the store parses, the parse runs
   without the network. A write of a package's value uses `edit_package`,
   as a patch edit does. The edit re-plans the package's dependencies and
   names under the new value.
5. A cached snapshot records the network access that its PKGBUILD ran with,
   on success or failure. Only a snapshot that matches the access of a lookup
   serves that lookup. This generalizes the tag that a failed parse carries.
6. The server parses the pristine of a patched source without the network.
   `refresh` applies the refreshing package's own patch. The network goes
   only to the PKGBUILD that the allowing package builds.
7. Whenever an entry's PKGBUILD ran with the network, `refresh` parses the
   entry again. Thus an allowed git package follows a version that it
   computes. When that parse fails on an unchanged commit, `refresh` keeps
   the previous entry and reports the failure.
8. Dependencies do not inherit the request's value, on any path that plans
   them.
9. A restore writes package values only to rows that it imports or
   overwrites. Unless the dump carries a value, an `Overwrite` drops a local
   `allow`.
10. Once roles exist, only administrators can set or reset the value. Only
    they can change the patch of a package whose own value is `allow`.

## Details

### Scope and precedence

The `scope` of `Setting::ParseNetwork` changes to `Scope::Package`
(`aurcache-common/src/settings.rs:262`). `write`
(`aurcache-utils/src/settings/mod.rs:291`) already branches on the scope.
From then on, the per-package routes in `aurcache-api/src/settings.rs`
accept the key. The deletion of a package also deletes its rows, and dumps
carry them.

A value resolves in this order, highest first:

1. `PARSE_NETWORK`, the pin
2. the package's own value
3. the server-wide value from the Settings page
4. `PARSE_NETWORK_DEFAULT`
5. the built-in default, off

| `PARSE_NETWORK` | Package value | Server-wide (Settings page, else `PARSE_NETWORK_DEFAULT`) | The package's parse |
|---|---|---|---|
| `false` | any | any | no network |
| `true` | any | any | network |
| unset | `true` | any | network |
| unset | `false` | any | no network |
| unset | none | on | network |
| unset | none | off or unset | no network |

`PARSE_NETWORK=false` is the deployment's "never". No package value, add
request or Settings page change gives a parse the network.

A package's access can change the dependencies and names that its PKGBUILD
declares. Thus a write or a reset of a package's value
(`aurcache-api/src/settings.rs:221`, `:283`) uses `edit_package`
(`package/update.rs:499`). The package's own value becomes one more field of
the edit, beside the patch, platforms and flags:

- **The parse.** The edit parses under the value that the package will
  have. That value is `resolve` over the stored values, with the new package
  value in place of the old value and the pin still first. The edit passes
  the result as `ParseScope::Fixed`. `Package(id)` would resolve the old
  value. `Fixed` of the new value alone would ignore the pin.

  The edit reads the stored values and then the row, as the store does.
  When the row no longer holds the source and the patch that the edit
  started from, the edit fails before the parse. The error is the error of
  a concurrent edit.
- **The commit.** In its transaction, the edit checks that the source,
  patch, platforms, flags and stored `parse_network` did not change after
  its read (`update.rs:527`). Thus a patch edit and a value write cannot
  commit edges from a parse under the wrong access. The check covers the
  package's own value only. A concurrent change of the server-wide value
  reaches the graph at the next update, as for any package that inherits
  it. The edit then commits the value, the names that the parse found, the
  edges and the state of the pending builds together.

  The names are the names that `record_source_names` (`source_facts.rs:47`)
  writes. Step 4 of the plan has that function take the edit's transaction,
  for a patch edit too. It checks the names before it writes them. Thus a
  refused name writes nothing.

  A value write checks the names before the transaction too
  (`ensure_names_free`), so that a taken name falls back as a failed parse
  does. A name that another package takes between the two checks fails the
  write, as a concurrent edit does. After the commit, the edit queues the
  first builds of new dependencies (`update_unbuilt`, `update.rs:810`) and
  collects the dropped dependencies (`collect_dropped`).
- **A failed re-plan.** A `deny` must always be writable. The re-plan of a
  value write can fail before the transaction. The causes are the parse,
  the resolution of dependencies, the plan of a new dependency, or a name
  that another package builds. In these cases, the edit commits the value
  alone. It leaves the edges as they are.

  A dependency that the re-plan inserted before the failure stays without an
  edge, as after a failed update or patch edit today. A database error and a
  concurrent edit still fail the write. A patch edit fails in all these
  cases, as an update does.

  The settings route answers 200 with a body that carries the error as a
  warning. Older clients ignore this warning. `Client::patch_setting` and
  `reset_setting` return it, and read an empty body from an older server as
  no warning. The config screen shows it beside the choice, and `aurcli raw`
  prints it.

A change of the server-wide value takes effect for a package that inherits
it at the next lookup of its source (see "The cache"). An example is the
`refresh` of the next version check. Only the package's dependency graph
waits for the package's next update, which resyncs it (`update.rs:319`).

### The environment: a pin and a default

Each server setting has at most one environment variable. That variable ranks
between the package value and the stored server-wide value (`resolve`,
`settings/mod.rs:158`). For `parse_network`, that order would let any
package override the deployment's `PARSE_NETWORK=false`. Thus the setting
takes the two-variable convention that worker settings use.

- **`SettingsMeta`** (`aurcache-common/src/settings.rs:63`) gains
  `env_role: EnvRole`. Every other setting has `EnvRole::ServerValue`, which
  means that its variable, if any, stands for the server-wide value, below a
  package's value. `ParseNetwork` has
  `EnvRole::Pin { default_env: "PARSE_NETWORK_DEFAULT" }`. The default
  variable is a constant `&'static str`. Thus `declared()` can chain it as it
  chains `env_name` (an `Option<&'static str>`). A test checks that it is
  `env_name` followed by `_DEFAULT`.
- **`resolve`** checks the variable of a pinning setting before the package
  value. It reads the default variable after the stored server-wide value.
  The steps for `EnvRole::ServerValue` settings do not change.
- **Both set.** The pin wins, and the server logs a warning at startup. A
  worker reports the same case in its effective configuration.
- **`env_decides`** (`settings/mod.rs:86`) answers yes for a pinned setting,
  whatever the package. Thus a pinned read never touches the database.
- **`SettingSource`** (`aurcache-common/src/settings.rs:9`) gains no variant.
  A pinned value reports `Env` ("forced by an environment variable"). A value
  from `PARSE_NETWORK_DEFAULT` reports `Default`, the default in effect. A
  worker reports its `_DEFAULT` as `EffectiveSource::EnvDefault`
  (`aurcache-common/src/worker_config.rs:190`). But a new `SettingSource`
  variant would fail to deserialize in every client that predates it.
- **Writes while pinned.** While `PARSE_NETWORK` pins the value, the server
  stores a write of `parse_network`, server-wide or for a package, without
  applying it. The stored value applies once the pin goes. The server
  already treats a stored server-wide value of another setting this way
  while the environment sets its variable, such as `BUILD_ON_NEW_VERSION`.
- **Frontend.** The Settings page and the package config screen already lock a
  row whose source is `Env` (`frontend-rs/src/screens/settings.rs:397`,
  `:584`, `screens/package/config.rs:179`). The same lock applies to the
  choices of the config screen and the wizard. For a pinning setting,
  `EnvHelp` (`settings.rs:310`), the hover text of every row, names both
  variables. `EnvNote` (`settings.rs:330`) and the note of the package field
  say "`$PARSE_NETWORK` pins this value. To manage it here, rename the
  variable to `$PARSE_NETWORK_DEFAULT`."
- **Declarations.** The metadata of a setting declares its variables.
  `server_env::ALL` does not. `declared()`
  (`aurcache-common/tests/server_env.rs:34`) chains the `default_env` of each
  pin beside its `env_name`. `keys_and_env_names_are_unique`
  (`aurcache-common/src/settings.rs:473`) covers it too.
- **Existing deployments** need nothing. `PARSE_NETWORK` already outranks
  the Settings page. Thus a deployment that sets it keeps that value for the
  parse of each package. The note above names the rename that lets package
  values apply. No shipped compose file or package sets the variable.

The other server settings keep their variable, if any. A separate change can
adopt the same convention for them later.

### Telling the store whose parse it is

The bare `network: bool` that goes from `SnapshotStore` to
`Bridge::from_env` (`pkgbuild.rs:220`) becomes an enum. The fetching methods
of the store take the scope in which to resolve it. The setting itself stays
a boolean, in storage and in the environment.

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

The pin outranks `Package` and `Server`. The store uses a `Fixed` value as
it is, with one check. Under `PARSE_NETWORK=false`, the store refuses
`Fixed(Allow)` with an error, so that the pin holds for every caller. The
add refuses such a request before it reaches the store (see "Add time").
`Fixed(Deny)` stays usable under `PARSE_NETWORK=true`, because a parse
without the network is never less safe.

`SnapshotStore::parse_network` (`snapshot.rs:275`) takes a `ParseScope` and
calls `settings::get(db, key::PARSE_NETWORK, pkg_id)`. `sourceinfo`,
`pkgbuild`, `archive_bytes`, `source_metadata`, `sourceinfo_and_metadata`
and `refresh` each gain the argument. The file methods (`list_files`,
`read_file`, `read_file_with_patch_status`) take no scope.

Every other call site in the list above that has a `packages::Model` passes
`ParseScope::Package(pkg.id)`. `pkg_deps` (`package/source_facts.rs:23`)
forwards it. Planned dependencies pass `ParseScope::Server`. An edit passes
the scope that "Scope and precedence" gives, and an add passes the scope
that "Add time" gives.

A caller can read a package's row minutes before the parse, as the version
check does. For `Package`, the store calls `settings::get` and then reads
the row. Each write commits a row and its value in one transaction. Thus,
when the row still holds the source and the patch that the store parses,
the value belongs to that row. Otherwise, the parse runs under `Deny`. An
old source or patch thus never runs under a value that a later write gave
to the new one.

Previews and the pristine of a patched source never get the network, whatever
the pin, the Settings page or `PARSE_NETWORK_DEFAULT` say. The section "The
cache" gives the reason for the pristine. A preview runs before the user
chooses anything. On a permissive server, it would otherwise source, with the
network, the very PKGBUILD that the user is about to add with `deny`. The
change preserves the files that the preview shows and the metadata that the
patched package uses. A preview only lists and reads files, and the facts of
a patched package come from its patched PKGBUILD, which keeps the package's
value.

Every lookup of an entry whose PKGBUILD ran, on success or failure, needs
the value to compare with the entry (see "The cache"). This costs one query
of `settings`, and for `Package` one of the row. An entry that a `.SRCINFO`
answered needs no read. A pinned server or a `Fixed` scope also needs no
read. `refresh` already reads the setting on every call.

### The cache

`SourceSnapshot` (`snapshot.rs:49`) gains `sourced: Option<NetworkAccess>`,
the access that the bridge ran with. It is `None` when a `.SRCINFO`
answered and the PKGBUILD never ran. It replaces `ParseFailure::had_network`
(`snapshot.rs:71`). A snapshot serves an access when `sourced` is `None` or
equal to that access. `is_valid_for` (`snapshot.rs:88`) makes this check: it
takes a `NetworkAccess` and applies to successes too. An entry serves a
lookup when it holds the lookup's patch and its active snapshot serves the
lookup's access.

Successes need the tag once a value can differ between packages. A success
from a parse with the network must not serve a package that denies it. A
preview's success must not serve a package that allows the network, because
a PKGBUILD that cannot connect can use a wrong fallback version.

A patched entry never sources its pristine with the network. The top level
of the pristine can be the very code that the patch replaces. Also, the
patched parse needs only the files of the pristine. A patched lookup that
checks the source out parses the pristine without the network, whatever the
scope. A patched lookup that reuses the files of a cached entry keeps that
snapshot and its tag as the pristine. Nothing runs in that case.

The store parses the patched PKGBUILD under the value of the scope. Thus an
`allow` covers the PKGBUILD that the package builds and nothing else.
`CacheEntry::is_valid_for` (`snapshot.rs:154`) no longer checks both
snapshots. The active snapshot decides.

When a parse fails, `fallback_pkgbase` (`snapshot.rs:991`) names the root
of the archive from the raw text of a `pkgbase=` or `pkgname=` line. A
value such as `${_repo##*/}` nests the archive, and then a patch finds no
PKGBUILD in it. Offline pristines make such failures common. Thus the root
of a failed parse becomes the constant `source`. That root only serves to
read the files of the pristine.

`archive_bytes` takes the name that the job carries and returns the
archive with that name as its root. When the cached root differs, it
repacks the archive. Its only caller serves the source of a job
(`aurcache-api/src/worker.rs:457`). A patched archive takes the pkgbase of
its patched parse as its root (`apply_patch_to_archive`, `snapshot.rs:1022`).
Thus a repack is rare: a git source after an upstream rename, a patch edit
that renames the pkgbase, or a source whose parse failed.

- `get_or_fetch` (`snapshot.rs:661`) returns a cached entry that serves the
  lookup. If no entry serves it, a lookup with a patch reuses the files of
  any cached entry and parses the patched PKGBUILD. A lookup without a patch
  reuses the pristine of a patched entry when that snapshot serves its
  access. In any other case, the store checks out the source, parses it
  again and replaces the entry. This change removes the `is_ok()` fast path
  (`snapshot.rs:677`), which serves any cached success without a read of
  the setting. Only an unpatched lookup of an unpatched entry that a
  `.SRCINFO` answered still skips the read.
- `refresh` (`snapshot.rs:629`) applies the patch that the caller gives it,
  which is the patch of the refreshing package. The cached patch can belong
  to another package or an add request. `refresh` ignores that patch. It
  checks out the source and parses the pristine on every call, as it
  does today. When a patch is set, it parses the pristine without the
  network.

  It replaces the entry when the commit moved or when the entry does not
  serve the lookup. It also replaces the entry when its active snapshot ran
  with `Allow`. Such a PKGBUILD computes its version from the network, and
  that version can change without a commit. Keeping that fresh parse costs
  nothing for an unpatched source. For a patched source, it costs one more
  parse of the patched PKGBUILD.

  When the commit did not move and the previous entry serves the lookup, a
  fresh parse that fails keeps the previous entry. `refresh` then returns
  the error, and the version check reports it as it reports any failed
  refresh (`SourceRefreshFailed`). Otherwise a network error, such as a
  rate limit on the `curl` of a `pkgver=$(curl …)`, would replace a good
  parse with a failure. The same rule holds for a patched package whose
  patched parse fails.

  When the patch does not apply to the fresh checkout, `refresh` still
  replaces the entry with an unpatched entry of that checkout. It also
  returns the patch error. Thus the source editor shows the files of that
  checkout, and the user can fix the patch against them.

  Every version check refreshes a git package. Thus a package whose PKGBUILD
  ran with the network follows the version that the PKGBUILD computes. A
  valid checked-in `.SRCINFO` still decides the version. An AUR package
  continues to follow the version from the AUR.
- The file methods use `get_or_fetch_any` (`snapshot.rs:721`), which returns
  any cached entry. Listing and reading files never needs a parse. On a
  miss, `get_or_fetch_any` parses under `Fixed(Deny)`.

Thus a changed value, for a package or for the server, takes effect at the
next lookup of each affected source whose PKGBUILD ran. No write invalidates
the cache. A restore needs no hook beyond the write of the right values (see
"Dumps").

### Add time

`AddPackage` (`aurcache-common/src/api/package.rs:7`) gains this field:

```rust
/// The network access of this source's PKGBUILD while the server parses it,
/// stored as the new package's `parse_network`. Absent, nothing is stored,
/// and the package inherits the server's value.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub parse_network: Option<NetworkAccess>,
```

The field has three states, because the design needs both directions.
`allow` is for the one PKGBUILD that needs the network on a server that
denies it. `deny` is for a source that must not get the network on a server
whose default allows it. That default comes from the Settings page or
`PARSE_NETWORK_DEFAULT`. A `deny` that is only possible after the add comes
too late, because the add is the first parse.

- **A re-add.** A single add and a bulk add share `add_resolved_source`
  (`add.rs:350`). It first looks for tracked rows without a patch that have
  the same `source_data` as the request. By then, an AUR source names its
  pkgbase (`resolve_source_pkgbase`, `add.rs:318`). When exactly one such row
  matches and the request carries no patched files, the add parses nothing
  from the request. It takes the already-tracked path instead.

  This also applies to a git source after an upstream rename of its
  pkgbase, because the row already builds what it names. A patched row never
  matches, because its name can come from its patch. An add of `foo` must
  not end at `foo-custom`.
- **The parse.** The add parses any other request as it does today
  (`resolve_srcinfo_to_spec`, `add.rs:163`). With the field, it uses
  `ParseScope::Fixed(access)`. Without the field, it uses
  `ParseScope::Server`. It never uses the value of a tracked row.
- **A new package.** `PlannedPackage` (`add.rs:70`) carries the request's
  value for the requested package. `persist_plan` (`add.rs:511`) writes it as
  `true` or `false` through `settings::write` in its transaction.
- **An already-tracked package.** A re-add takes the already-tracked path
  (`finalize_package_add`, `add.rs:206`). So does a parse that names a
  tracked pkgbase (`package_exists`, `add.rs:137`). This path marks the row
  as directly requested. It calls `refresh_source_metadata` under the row's
  own value and patch. It ignores the request's patch, as it does today.

  This path refuses a request that carries the field, with a 400 that
  changes nothing. The 400 points to
  `PATCH /package/<pkgbase>/settings/parse_network`, which sets the value of
  a tracked package. For a re-add, the refusal comes before the add parses
  anything.
- **Under a pin.** The server refuses a request whose value contradicts
  `PARSE_NETWORK`, before it fetches or parses anything. Its 400 response
  names the variable. If the server ignored the value, an `allow` would fail
  later, with the cause one step removed. And the server would source the
  PKGBUILD of a `deny` request with the network.

  A settings write under the pin stores its value instead, because that
  value decides no parse until the pin goes. An add's value decides the
  parse that the add runs at once. The server stores a value that agrees
  with the pin.
- **Batches.** `AddPackages` does not gain the field. A batch shares its
  targeting across all its sources. One value for a whole batch is the
  server-wide setting under another name. A source that fails in a batch
  reports the reason, and the user then adds it on its own.
- **CLI.** The CLI gains `aurcli pkg add --parse-network allow|deny`
  (`AddPackageArgs`, `aurcache-cli/src/cli.rs:624`), a clap value enum over
  `NetworkAccess`. When the flag is absent, the meaning is visibly
  "inherit". A `--no-parse-network` flag would instead read as the default.
  The flag sends the single-package request, as `--patch` does
  (`aurcache-cli/src/packages.rs:150-158`). The CLI refuses the flag with
  more than one package.
- **Error text.** `explain_network_need` (`pkgbuild.rs:324`) explains a
  failed parse, patched or not. It knows only that the parse had no
  network. The cache keeps its text with a failure, and that failure serves
  every scope of the same access. Thus the text names every way out: set
  the package's `parse_network`, or add the source with `allow`. For a
  dependency, the way out is to add it on its own first.

  Today, the retry of a `?signed/` source URL returns its error without the
  hint (`retry_fixed`, `pkgbuild.rs:396`). Steps 1 to 4 hold the other
  fixes of today, but step 9 fixes this one. The fix is one line beside the
  hint text that step 9 rewrites, and the test of the hint in step 9 covers
  it. A pull request of its own would add a review for that one line.
- **Compatibility.** The field travels only in a request. An older server
  ignores it, because `AddPackage` does not deny unknown fields. On such a
  server, an `allow` fails as the add does today, and the server does not
  honour a `deny`. The CLI does not check the release of the server first,
  because nothing compares version strings
  (`aurcache-common/src/version.rs:9`). No response carries `NetworkAccess`,
  and settings responses keep `parse_network` as a boolean entry.
- **Scope of the field.** The field is about the network during the server's
  parse and nothing else. A later design for per-package grants at build
  time (`sandbox-attempt-awareness.md`, section 6) can include it in a
  broader structure.

### Dumps

A dump carries package values for `parse_network`. A restore writes package
values of every setting only to rows that it imported or overwrote.
`write_rows_txn` records the id only of such a row. A `Skip` row keeps its
own values. A `MergePatches` row also keeps its own values, and its own
source too.

An `Overwrite` gives the row the dump's source. Thus, when the dump carries
no value, it also deletes a local `allow`. An `allow` for the old source
must not pass to the new source. A local `deny` stays, because its removal
would lift a restriction that nobody chose to lift. When the dump carries a
value, the row takes it, `allow` included.

An older server drops the package values (`write_settings`,
`restore.rs:1024`). Thus a dump writes `schema_version` 2 when a package
carries a `parse_network` value, and 1 otherwise. `DUMP_SCHEMA_VERSION`
(`aurcache-common/src/api/dump.rs:22`) becomes 2, the newest version that a
restore reads. An older server then refuses only a dump that carries a
package value.

### Dependencies

Every path that plans a dependency parses it under `ParseScope::Server`,
whatever the request said. These paths are:

- the add (`plan_dependency_recursive`, `add.rs:363`)
- the graph resync of an update, which the third pass of a restore also
  runs, through `insert_dependency` (`update.rs:655`)
- the re-plan of an edit, also through `insert_dependency`
- a replacement (`add_dependency`, `replace.rs:478`)

The user gives the request's value for a PKGBUILD that they examine. The add
finds the dependencies by a walk of the graph, and the user did not see any
of them.

This costs little. A dependency is always an AUR source, and the AUR
requires a `.SRCINFO`. Thus the PKGBUILD of a dependency runs only when that
`.SRCINFO` does not parse. On a server that denies the network, such a
dependency fails the add with its parse error. The way out is to add the
dependency first, on its own, with `allow`. Then the plan finds it tracked
(`package_exists`, `add.rs:137`) and does not parse it.

A dependency that the user adds this way is directly requested. Thus the
removal of its dependent does not remove it.

A permissive server parses the dependencies of a denied package with the
network. A `deny` is a judgement about one PKGBUILD, not about its
dependencies. If a dependency is itself known to be risky, the user adds it
first with `deny`, in the same way.

### Two packages on one source

`SourceData::cache_key` (`aurcache-common/src/source.rs:244`) identifies the
source, not the package. Two rows share a source in these cases:

- The patched files of an add rename the pkgbase, on a git or an AUR source.
- An add repeats a git source after an upstream rename. A database can
  already hold such a pair, and an add with patched files still creates one.
- The add plans an AUR dependency while the server tracks a patched rename of
  its source.
- A restore imports such rows.

If two such packages disagree on the setting or the patch, the store
rebuilds the entry whenever the other package used it last. This is slow and
correct.

### Trust, UI and the activity log

AURCache has no roles today. Any user who can sign in can already change the
server-wide value. Thus the package value is open to the same people.

The parse runs on the server host, so the value of `parse_network` is a
decision about the server. Thus, once roles exist, only administrators can
set `parse_network`. This applies server-wide, for a package, and through an
add request. The server refuses an add request from a member when it carries
the field at all. For a package, a reset needs the same rights as a write
(`PATCH` and `DELETE /package/<pkgbase>/settings/<key>`,
`aurcache-api/src/settings.rs:221`, `:283`). The reason is that a reset
lifts a `deny` on a permissive server.

As a consequence, a permissive server parses with the network every source
that a member adds.

A patch is code that runs under the package's value. Once roles exist, a
change to the patch of a package whose own value is `allow` also needs an
administrator. This rule applies on both routes that set a patch:
`PUT /package/<pkgbase>/source/file` (`aurcache-api/src/package.rs:439`) and
`PATCH /package/<pkgbase>` (`:309`). Both routes parse the new patch under
the package's value (`edit_package`, `package/update.rs:499`). Without the
rule, a member can add a top-level `curl` to an allowed package.

An `allow` that a package inherits needs no such rule, because a member gets
the same network for any source that they add. A `MergePatches` restore that
adopts a dump's patch also parses it under the package's value
(`fill_source_facts`, `restore.rs:1062`). Restoring is an administrator's
action. Until roles exist, `PARSE_NETWORK=false` is the control that no
signed-in user can lift.

In the scopes of `design/proposed/api-tokens.md`, three things need
`settings:write`, as the server-wide value does, and not only
`packages:write`:

- the package value
- an add request that carries the field
- a patch change of a package whose own value is `allow`

This amends that doc, which puts package settings under `packages:write`.

Each place that gives `allow` must state what `allow` grants. The top level of
the PKGBUILD runs on the server host, with the network position of that
host, at every version check. Its content can change with any upstream
commit. The rest of the parse profile does not change (no server state, no
secrets in the environment, no writes, 60 s).

- **Package config screen** (`frontend-rs/src/screens/package/config.rs:115`):
  a three-way choice beside "Persist build dir", as in the add wizard:
  "Server default (denied)", "Allow", "Deny". The first option names the
  value that the package inherits, which `GET /settings` gives. The choice
  shows the package's own value, or the first option when the package has
  none. It writes nothing until the user picks another option: "Allow" and
  "Deny" write that value, and the first option resets the package value.
  Thus a package that inherits `deny` takes its own `deny` without a parse
  under `allow` on the way.
- **Add wizard** (`frontend-rs/src/screens/package_add.rs`): a three-way
  choice, "Network while parsing": "Server default (denied)", "Allow",
  "Deny". The wizard offers it when it adds a single source, queued or typed,
  as it offers the editor (`single_source`, `package_add.rs:755`). The first
  option is the default selection and names the server-wide value from
  `GET /settings`. The help text of "Allow" states what `allow` grants. The
  wizard sends a source with "Allow" or "Deny" through `POST /package`
  (`frontend-rs/src/progress.rs:555`), as it already does for a source with
  edits. The choice returns to the server default whenever the single source
  changes, typed or queued.
- **Settings page**: the description of the server-wide toggle
  (`frontend-rs/src/screens/settings.rs:128`) says that it is the default for
  every package.
- **Activity log**: a change on the config screen already records
  `SettingChanged { key, pkg }` (`aurcache-api/src/settings.rs:237`). An add
  that stores a value on its new package emits the same event beside
  `PackageAdded`, by the same user. No new event.

### Docs

Each doc changes in the step that changes what it describes:

- **The order of a value** (step 5):
  - the resolution order and the `PARSE_NETWORK` row of
    `docs/docs/Configuration/environment-variables.md`, with a new
    `PARSE_NETWORK_DEFAULT` row
  - the precedence line in `AGENTS.md`
  - the doc of `SettingSource` (`aurcache-common/src/settings.rs:5`)
  - the header of `aurcache-utils/src/settings/mod.rs`
- **Tagged successes** (step 6):
  `docs/docs/Configuration/package-parsing.md` (lines 75-77) says that the
  server does not parse a source again after a successful parse when the
  setting changes. This step limits that note to a source that a `.SRCINFO`
  answered.
- **The package value** (step 8): the same page describes it in place of "a
  global setting today". It also says that previews and the pristine of a
  patched source never get the network.
- **The add flag** (step 9): the same page, and the CLI's help.

`design/proposed/sandbox-attempt-awareness.md` already calls `parse_network`
the per-package escape hatch. This design makes that true.

## Plan

Each step is one pull request that builds and tests alone. Steps 1 to 4 fix
defects that exist today, and do not depend on the rest. Step 4 builds on
#528. Step 9 also carries a one-line fix of today (see "Error text").

1. **Restore writes package values only to rows that it imports or
   overwrites.** `write_rows_txn` records the id only of a row that it
   imports or overwrites. `write_settings` keeps its signature, and it
   already skips a row without an id. Thus a `Skip` or a `MergePatches` row
   gets no package value.

   Both cases are already bugs for every package setting. The restore
   overwrites the values of a skipped row for every key that the dump
   carries. A merged row keeps its own source, but takes values that belong
   to the dump's source. This fix comes first, so that a later restore
   cannot replace a local `deny` with a dump's `allow`.

   Tests: a `Skip` restore, and a `MergePatches` restore that adopts a
   patch, each keep the package's own values.
2. **`refresh` applies the package's own patch.** It takes the patch of the
   package that it refreshes, and replaces an entry that holds another
   patch. When that patch does not apply, it caches the fresh checkout
   unpatched and returns the error. A build that was queued before such a
   refresh then fails to get its source (see "Known limitations"). Today it
   reapplies the entry's patch. Thus, when two packages share a source and
   the patch of one no longer applies, the update of the other fails.

   Tests:
   - two packages on one source with different patches each refresh to
     their own patch
   - a patch that no longer applies leaves the editor with the files of the
     new commit
3. **A constant fallback root and the job's archive root.** The root of a
   failed parse becomes `source`, in place of `fallback_pkgbase`. A patched
   archive takes the pkgbase of its patched parse as its root.
   `archive_bytes` roots a job's archive at the job's pkgbase.

   Tests:
   - a PKGBUILD that fails to parse still takes its patch
   - a patch that renames the pkgbase at the add gives the job an archive
     under the row's name
   - a git source after an upstream rename gives the job an archive under
     the row's name
4. **A patch edit records its names.** `record_source_names` takes the
   transaction of its caller instead of opening its own. `edit_package`
   records the names of a patch edit in its transaction, with the edges.
   Today, a patch edit leaves the names to the next update. When the patch
   adds a split package, publish refuses a build that is already in the
   queue.

   Tests:
   - a patch edit that adds a split package records its name with the
     edges
   - a patch edit that adds a name that another package builds changes
     nothing
5. **Pin and default in the environment.** This step covers `EnvRole`,
   `resolve` and `env_decides` for a pinning setting, and the declaration of
   `PARSE_NETWORK_DEFAULT`. It also covers the startup warning, `EnvHelp` and
   `EnvNote` on the Settings page, and the docs on the order. The setting is
   still global in this step. Thus `PARSE_NETWORK` behaves as it does today,
   and only the default variable is new.

   `scripts/test-frontend.sh:280` asserts that the row names
   `$PARSE_NETWORK`. It gains a check for `$PARSE_NETWORK_DEFAULT`. The pull
   request includes a screenshot of the new hover text and note.

   Tests:
   - the pin and the default around a stored server-wide value
   - the pin wins when the environment defines both variables
   - the order of an `EnvRole::ServerValue` setting does not change
6. **The store's scope.** This step covers `NetworkAccess`, `ParseScope`, and
   `sourced` on the snapshot in place of `ParseFailure::had_network`. It also
   covers the lookup rules in `get_or_fetch`, and the change that makes every
   call site pass its package. In this step, `Package` still resolves the
   server-wide value, and the file methods still parse a miss under it, so
   no parse changes its access. `package-parsing.md` says that the server
   keeps a successful parse when the setting changes. This step limits that
   note to a source that a `.SRCINFO` answered.

   Tests:
   - the store refuses `Fixed(Allow)` under `PARSE_NETWORK=false`
   - a success that the cache holds under one access gets a new parse for a
     lookup under the other access
   - the store serves a `.SRCINFO`-backed entry without a read of the
     setting
   - the existing tests on a changed server-wide value continue to pass
7. **A re-add does not parse the request.** `add_resolved_source` looks for
   the tracked rows before the parse (see "Add time"). Without this check, a
   re-add on a permissive server would parse a denied package with the
   network after step 8. The check does not need the request field.

   Tests in `aurcache-utils/tests/add.rs`:
   - a re-add of the exact source of an unpatched package, without patched
     files, finds the package without a parse of the request
   - an unpatched add of a source whose only row is a patched rename with
     other package names adds a new row
   - patched files that rename the pkgbase and its package names add a
     second row
8. **Package scope.** This step covers `Scope::Package`, the package's own
   value for `Package` and the check of the row's source and patch.
   Previews and patched pristines get no network, and `refresh` parses
   `Allow` entries again. The value becomes a field of `edit_package`. The
   overwrite branch of `write_rows_txn` drops a local `allow`, and a dump
   writes `schema_version` 2 when a package carries a value. Then a user can
   allow a tracked package with a write of its value
   (`PATCH /package/<pkgbase>/settings/parse_network`).

   The settings routes return the warning in their response.
   `Client::patch_setting` and `reset_setting` return the warning, and read
   an empty body as no warning. The frontend's call site takes the new type.
   Step 10 shows the warning.

   Tests:
   - a package value under the pin and without the pin
   - a parse for a package whose row no longer holds the parsed source and
     patch runs without the network
   - a preview does not poison the entry of a tracked package
   - for a patched package that allows the network, the store parses its
     pristine without the network
   - a refresh by a package that allows the network parses again with the
     commit unchanged, and keeps the previous entry when that parse fails
   - a value that adds a dependency commits with its edge, and the
     dependency gets its first build
   - a value that adds a split package records its name with the edges
   - the edit refuses a value write that races a patch edit
   - the edit still writes a `deny` whose parse, dependency resolution or
     names fail, and the response carries the error
   - an `Overwrite` restore without the value drops a local `allow` and
     keeps a `deny`
   - a dump has version 2 only when a package carries a value
   - a strict server re-adds a package that allows the network, and a
     permissive server does not source a package that denies it
9. **Add request.** This step covers `AddPackage::parse_network`, the
   request's scope and the value that `persist_plan` writes. It also covers
   the refusals, the `SettingChanged` event,
   `aurcli pkg add --parse-network allow|deny` and the hint. It also fixes
   the hint after a `?signed/` retry (see "Error text"). The frontend sends
   `parse_network: None` until step 10.

   Tests in `aurcache-utils/tests/add.rs`:
   - the add parses the requested source with the request's value, in both
     directions, but does not use that value for its dependencies. The
     stored row matches.
   - a re-add with patched files parses under the server-wide value, not
     under the row's `allow`
   - the server refuses an add that carries the field and finds the package
     tracked, before or after the parse. The refusal changes nothing.
   - a dependency that needs the network fails with the hint
   - a `?signed/` source whose PKGBUILD needs the network fails with the
     hint after the retry
10. **Frontend.** This step covers the config-screen choice with the write's
    warning, the wizard choice and the Settings page wording. The pull
    request includes screenshots.

## Known limitations

- An `allow` is for a source, not for a reviewed revision. An upstream
  commit can change what the PKGBUILD fetches or runs, and the next version
  check runs it.
- The server image has no `git`. Thus `allow` does not help a PKGBUILD that
  runs `git ls-remote` there. A native install uses whatever the host has.
- As root, `deny` needs Landlock: Linux 6.7 or newer, with Landlock
  enabled. Without it, every parse can already connect, and the setting
  changes nothing. A server that does not run as root needs Linux 6.12 and
  refuses every parse on an older kernel. `deny` blocks TCP only. A parse
  can still send UDP, which includes DNS.
- On a server that denies the network, the user must add a dependency that
  needs the network by hand first. The server marks that dependency as
  directly requested, so it stays when the user removes its dependent.
- A batch cannot set the value for one of its sources.
- Only a re-add of the exact source of an unpatched package, without patched
  files, skips the request's parse. The add parses these cases under the
  request's value or the server-wide value:
  - a git source that differs from the tracked row's source (another URL,
    ref or subfolder)
  - the source of a patched package
  - a request with patched files

  Without `deny` in the request, a permissive server then sources the
  PKGBUILD of such a denied package once with the network. A valid
  `.SRCINFO` prevents this, except for a request with patched files, whose
  patched PKGBUILD always runs. On a strict server, such a re-add of a package
  that needs `allow` fails with the parse error, instead of finding it
  tracked.
- A re-add of a git source after an upstream rename finds the unpatched row
  of the old name, which already builds it. It does not add the new name.
- A change of the server-wide value, or of the environment, reaches the
  dependencies of a package that inherits it only at that package's next
  update.
- An older server ignores the field. Thus it does not honour a `deny` from
  the CLI or another client, and nothing reports this.
- An older server refuses a dump that carries a package value of
  `parse_network`.
- When a patch no longer applies to a new commit, a build that was queued
  before the refresh fails to get its source. Today, a restart or an
  eviction has the same effect.
- A PKGBUILD that falls back to a placeholder version on a network error
  (`pkgver=$(curl … || echo 0)`) parses without an error. `refresh` keeps
  that parse, and the version check records the placeholder as the upstream
  version. A placeholder that compares newer than the built version marks
  the package out of date. With `build_on_new_version`, on by default, the
  server then queues a rebuild. A lower placeholder, such as 0, can clear
  the out-of-date flag until the next check.
- A changed value costs each affected source one parse at its next lookup.
  For an unpatched source, that lookup also fetches the source. Two packages
  that share a source and disagree pay this cost on every alternation. Each
  refresh of a patched package that allows the network parses its patched
  PKGBUILD once more. A lookup of an entry whose PKGBUILD ran costs a query
  of `settings`, and for a package one of its row, cache hit or not. The pin
  or a `Fixed` scope saves these queries.
- An update that parsed before a value write can commit its graph after
  that write. The next update repairs the graph. A patch edit has the same
  race today. Pull request #528 closes it for a patch edit, but not for a
  value write, because the value is not in the package row.
- An edit resolves the dependencies against the names that the row holds
  before the edit. When a parse moves a name from the package's own names to
  its dependencies, the edit drops that edge. The next update adds it. A
  patch edit does the same today.
- A restore that cannot parse a parent does not rebuild its edges. It then
  removes the parent's dependency-only packages, with their values. This is
  true today for every package setting. Pull request #527 fixes it.
- A dump reads the packages and their settings in two queries. A concurrent
  `Overwrite` restore or patch edit can thus pair a value with another
  source or patch. This is true today for every package setting. Pull
  request #529 fixes it.

## Alternatives

- **A plain `parse_network: bool` on the add request.** This needs one fewer
  type, and `true` covers the common case. It cannot say `deny` on a server
  whose default allows the network. The add is the first parse, so a value
  that comes after the add is too late. Not chosen.
- **A general capability set for the parse** (`grants: [network, …]`). It
  leaves room for more, but TCP is the one thing that the parse profile can
  safely grant. Writes, or reads of the server's state, would defeat the
  sandbox. It cannot express `deny` without a second list. Build-time grants
  are a different question, with their own design. Not chosen.
- **A one-off allowance on the add, with nothing stored.** This is the
  smallest change: the request field and nothing else. The add succeeds and
  the first version check fails, so the package no longer follows its
  upstream. Not chosen.
- **Store the field on a package that the add finds tracked.** This saves a
  request. But it needs a match of the request to the row, patch included.
  After any upstream commit, a patch that the server rebuilds from patched
  files differs from the patch of the row. The settings route does the job.
  Not chosen.
- **Retry after failure as the only add-time path** (the error offers "allow
  the network for this source and retry"). This needs a machine-readable
  failure kind, where the hint is a text heuristic. It also needs the same
  request field underneath. A script cannot answer a prompt. This path is
  worth adding to the wizard later, on top of the field.
- **A server-wide allowlist of sources** (a list setting of pkgbases or URL
  patterns). It works before a row exists, and it covers dependencies
  without an add field. It costs a list-valued setting with its own editor,
  and a second mechanism beside package settings. Its entries outlive the
  packages that a user added them for. The wizard cannot offer it where the
  failure shows. Not chosen.
- **A field on `SourceData`.** The choice would travel with the source and
  enter the cache key for free. But `SourceData` is the source's identity
  (duplicate checks, labels, checkout directories, dumps). A policy inside it
  makes a settings change a change of source. Not chosen.
- **Dependencies inherit the request's value.** This needs one line in the
  plan. It would give the network to PKGBUILDs that nobody chose, for a case
  that the AUR's `.SRCINFO` requirement makes rare. Not chosen.
- **Tag failures only.** This keeps the `is_ok()` fast path, so a cached
  success needs no read of the settings. But the cache would then serve a
  package that denies the network a success from a parse with the network.
  It would also serve a package that allows the network a success that a
  preview parsed without it. Not chosen.
- **Drop a source's entry on a write of its package's value**, instead of
  tagging. This needs less code in the store. But it is wrong after a
  restart. A preview can cache a parse without the network before the
  version check reaches a package that allows it, and only a tag records
  this. Also, whichever of two packages on one source parses first would
  decide for both. Not chosen.
- **Write the value lazily.** The existing settings route stores the value
  with no change to `edit_package`, and the next update re-plans the
  package. But a build that is already queued runs with the old graph and
  names until that update. The user also sees the effect of `allow` or
  `deny` on the graph only then. An eager write reports a failed parse in
  its response, and a queued build runs with the graph of the new value. Not
  chosen.
- **One cache entry per source and value.** This removes the alternation for
  two packages that disagree. Every lookup, removal and refresh then handles
  two keys per source, for the rare case of two packages on one source. Not
  chosen.
- **Keep one variable, with the usual `Package -> Env -> Global` order.**
  This needs no change to `resolve`. But the environment then cannot say
  "never". Also, the lock of the package screen on an `Env` value would hide
  a choice that the API accepts. Not chosen.
- **Parse on a worker.** The server would never source a PKGBUILD that can
  open a connection. It needs a new job kind, and thus the next worker
  protocol. It also makes the add and the version check wait for a worker.
  This is too large for this problem. If a later change does it, the package
  setting stays the switch.
- **Patch the PKGBUILD instead** (hard-code `pkgver` in a patch). This works
  today with no change. But it loses the version that the PKGBUILD computes,
  so the package no longer follows its upstream.
