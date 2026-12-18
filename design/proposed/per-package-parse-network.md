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

File and line references are to `upstream/master` at `dce553f0`. There, a
failed parse records its reason and whether it had the network, and the
Settings page has a toggle for the server-wide value. The server image ships
`curl` but not `git`.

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
  (`package/add.rs:163`, `:363`), a bulk add (`package/bulk_add.rs:130`), and
  the add wizard's preview routes (`aurcache-api/src/package.rs:494`, `:515`).
  With one: the version check (`aurcache-scheduler/src/update_version_check.rs:168`,
  `:176`, `:239`), an update or an edit (`package/update.rs:277`, `:310`,
  `:319`, `:510`), a replaced dependency (`package/replace.rs:177`), the
  metadata refresh (`package/metadata.rs:165`), a restore (`restore.rs:1070`),
  a job's description (`job_descriptor.rs:47`) and its source archive
  (`aurcache-api/src/worker.rs:457`), and the source editor's routes
  (`package.rs:390`, `:425`, `:455`).
- **The cache holds one entry per source, and only a failure is tagged.** A
  failed parse records whether it had the network
  (`ParseFailure::had_network`, `snapshot.rs:71`). `is_valid_for`
  (`snapshot.rs:88`, `:154`) treats a failure under the other value as a
  miss, in `get_or_fetch` and in `refresh` (`snapshot.rs:642`), which also
  rebuilds when the commit moved. A success records nothing and serves either
  value. `get_or_fetch` therefore reads the setting only on a miss or a
  cached failure (`snapshot.rs:675`).
- **The Settings page has the server-wide toggle**
  (`frontend-rs/src/screens/settings.rs:125`). A value set in the environment
  locks it.
- **The server image has `curl` and no `git`** (`docker/server.Dockerfile:89`),
  so it cannot parse a PKGBUILD that runs `git ls-remote`, with the network
  or without.

## Proposal

1. `parse_network` becomes `Scope::Package`. The server-wide value stays, as
   the default for packages that set nothing and as the value for sources
   that are added without a value of their own.
2. Its environment follows the worker settings' convention
   (`design/implemented/worker-configuration.md`): `PARSE_NETWORK` pins the
   value for the server and every package, and `PARSE_NETWORK_DEFAULT` sets a
   default that the Settings page and a package can override. A value
   resolves `Pin -> Package -> Global -> Environment default -> Default`.
3. `POST /package` takes an optional `parse_network`, `allow` or `deny`.
   The requested source is parsed with that access, and the add stores it as
   the new package's own value, in the transaction that inserts its row.
   Absent, the package inherits. `aurcli pkg add --parse-network allow|deny`
   and a three-way choice in the add wizard send it.
4. Every parse for a tracked package resolves the setting with the package's
   id. `SnapshotStore` is told whose parse it is running, rather than reading
   the server-wide value on its own.
5. A cached snapshot records the network access that its PKGBUILD was sourced
   with, success or failure, and a request is only served by an entry that
   matches its own. This generalizes the tag that a failed parse carries.
6. Dependencies that an add pulls in do not inherit the request's value.

## Details

### Scope and precedence

`Setting::ParseNetwork`'s `scope` changes to `Scope::Package`
(`settings.rs:262`). `write` (`aurcache-utils/src/settings/mod.rs:291`)
already branches on the scope, the per-package routes in
`aurcache-api/src/settings.rs` accept the key from then on, a package's rows
are deleted with it, and dumps carry them.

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
request or Settings page change gets a parse the network.

### The environment: a pin and a default

Server settings have one variable each today, which sits between the package
value and the stored server value (`resolve`, `settings/mod.rs:158`). For
`parse_network` that order would let any package override the deployment's
`PARSE_NETWORK=false`. The setting therefore takes the two-variable
convention that worker settings use.

- **`SettingsMeta`** (`aurcache-common/src/settings.rs:63`) gains
  `env_role: EnvRole`, with `EnvRole::Override` (the variable sits below the
  package value, as today) for every other setting and `EnvRole::Pin` for
  `ParseNetwork`. A pinning setting's default variable is its `env_name`
  with `_DEFAULT` appended, from one method on `SettingsMeta`, so the name is
  written nowhere else.
- **`resolve`** checks a pinning setting's variable before the package value,
  and reads its `_DEFAULT` variable after the stored server value. The steps
  for `EnvRole::Override` settings are unchanged.
- **`env_decides`** (`settings/mod.rs:86`) answers yes for a pinned setting
  whatever the package: a pinned read never touches the database, which also
  removes the per-lookup read described below for a pinned server.
- **`SettingSource`** (`aurcache-common/src/settings.rs:9`) gains no variant.
  A pinned value reports `Env`, whose meaning ("forced by an environment
  variable") becomes exact for this setting. A value from
  `PARSE_NETWORK_DEFAULT` reports `Default`: it is the default in effect,
  which is also how a worker reports its `_DEFAULT`. A new variant would fail
  to deserialize in every client released before it.
- **Writes while pinned** are stored and not in effect, as a stored server
  value is today under a set variable. Removing the pin brings them back.
- **Frontend.** The Settings page and the package config screen already lock
  a row whose source is `Env` (`frontend-rs/src/screens/settings.rs:397`,
  `:584`; `screens/package/config.rs:179`), so both toggles show locked under
  a pin with no new logic. `EnvNote` (`settings.rs:330`) and the package
  field's note say, for a pinning setting, "pinned by `$PARSE_NETWORK`;
  rename it to `$PARSE_NETWORK_DEFAULT` to manage it here". The wizard shows
  its choice locked when the server-wide entry's source is `Env`.
- **Declarations and docs.** Settings' variables are declared by their
  metadata, not in `server_env::ALL`. `declared()`
  (`aurcache-common/tests/server_env.rs:34`) chains each pinning setting's
  `_DEFAULT` name beside its `env_name`, and `keys_and_env_names_are_unique`
  (`settings.rs:473`) covers it too. `environment-variables.md` gets a
  `PARSE_NETWORK_DEFAULT` row, and the `PARSE_NETWORK` row says that it pins.
- **Existing deployments** need nothing. No package value exists before this
  change, and `PARSE_NETWORK` already outranks the Settings page, so a
  deployment that sets it parses exactly as before. What it gives up is the
  new per-package value, and the note above names the rename that gets it.
  No shipped compose file or package sets the variable.

The other server settings keep their single variable; they could adopt the
same convention later, as a separate change.

### Telling the store whose parse it is

The bare `network: bool` that runs from `SnapshotStore` down to
`Bridge::from_env` (`pkgbuild.rs:220`) becomes an enum, and the store's
fetching methods take the scope to resolve it in:

```rust
/// Whether a PKGBUILD may open TCP connections while the server parses it.
/// In `aurcache-common`: the add request carries it too.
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
is: the add refuses a request that contradicts the pin before it reaches the
store (see "Add time").

The setting itself stays a boolean (`true`/`false` stored and in the
environment); `NetworkAccess` is what a resolved value is called once it
leaves the settings code.

`SnapshotStore::parse_network` (`snapshot.rs:275`) takes a `ParseScope` and
calls `settings::get(db, key::PARSE_NETWORK, pkg_id)`. `sourceinfo`,
`pkgbuild`, `archive_bytes`, `source_metadata`, `sourceinfo_and_metadata`,
`refresh`, `list_files`, `read_file` and `read_file_with_patch_status` each
gain the argument. Every call site listed above that has a `packages::Model`
passes `ParseScope::Package(pkg.id)`; `pkg_deps`
(`package/source_facts.rs:23`) forwards it. Bulk add and planned dependencies
pass `ParseScope::Server`.

The preview routes pass `ParseScope::Requested(NetworkAccess::Deny)`: a
preview never gets the network. It only lists and reads files, and it runs
before the user has chosen anything, so on a permissive server it would
otherwise source, with the network, the very PKGBUILD that the user is about
to add with `deny`. A source whose parse needs the network is listed under
the pkgbase that `fallback_pkgbase` (`snapshot.rs:991`) reads from the
PKGBUILD's text. This holds under `PARSE_NETWORK=true` as well.

The value is needed for every lookup of an entry whose PKGBUILD ran, success
or failure, to compare it with the entry (see "The cache"). That is one query
of `settings` per store call, which reads the server's row and the package's
together. Master reads it only on a miss or a cached failure. The cost falls
on every patched package and every source without a usable `.SRCINFO`; an
entry that a `.SRCINFO` answered still needs no read. `refresh` already reads
the setting on every call. A pinned server and a `Requested` scope skip the
read.

### The cache

`SourceSnapshot` (`snapshot.rs:49`) gains `sourced: Option<NetworkAccess>`:
the access that the bridge ran with, or `None` when a `.SRCINFO` answered and
the PKGBUILD never ran. It replaces `ParseFailure::had_network`
(`snapshot.rs:71`), and `ParseFailure` keeps only its reason. A snapshot serves a request when `sourced` is `None` or equals
the access that the request's scope resolves to; an entry serves it when both
its patched and its pristine snapshot do. That is `is_valid_for`
(`snapshot.rs:88`, `:154`), taking a `NetworkAccess` and applied to successes
too.

Successes need the tag once a value can differ between packages. A success
parsed with the network must not serve a package that denies it. A preview's
success, parsed without the network, must not serve a package that allows
it: a PKGBUILD can fall back to a wrong version when it cannot connect.

- `get_or_fetch` (`snapshot.rs:661`) loses its `is_ok()` fast path
  (`snapshot.rs:675`), which serves any cached success without reading the
  setting. The fast path that remains is for an entry with the same patch
  whose snapshots both have `sourced: None`. Any other entry is compared with
  the resolved value, which costs the read described above. An entry with
  the same patch that serves the request is returned. When only the pristine
  snapshot serves it, the patch is applied to it again, as `get_or_fetch`
  already does for an entry under another patch. Otherwise the source is
  checked out and parsed again under the resolved value, and the entry is
  replaced.
- `refresh` (`snapshot.rs:629`) keeps its rule (`snapshot.rs:642`): it
  rebuilds when the commit moved or the entry does not serve the request,
  now under the scope's value.
- `get_or_fetch_any` (`snapshot.rs:721`) is unchanged: listing and reading
  files never needs a parse, so any entry will do. The scope only decides how
  a miss is parsed.

A value that changes, for a package or for the server, therefore takes effect
at the next lookup of each affected source, and only for sources whose
PKGBUILD was actually run. As on master, no write path invalidates anything,
and a restore that writes package values needs no hook either.

The tag also covers what dropping entries on a write would miss. After a
restart, a preview of a source (always `Deny`) can cache a parse before the
version check reaches the package that tracks it. If that package allows the
network, the version check's `refresh` finds the commit unchanged, and only
the tag says that the entry was parsed without the network.

### Add time

`AddPackage` (`aurcache-common/src/api/package.rs:7`) gains

```rust
/// The network access of this source's PKGBUILD while the server parses it,
/// stored as the new package's `parse_network`. Absent, the package
/// inherits the server's value and nothing is stored.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub parse_network: Option<NetworkAccess>,
```

Three states, because both directions are needed: `allow` for the one
PKGBUILD that needs the network on a server that denies it, `deny` for a
source that should not get it on a server whose default (Settings page or
`PARSE_NETWORK_DEFAULT`) allows it. A `deny` that could only be set after the
add would come too late: the add is the first parse.

- **Parse and store.** `add_package` (`aurcache-api/src/package.rs:274`)
  passes the field to `package_add` (`package/add.rs:289`), which hands
  `ParseScope::Requested(access)`, or `ParseScope::Server` when it is absent,
  to `resolve_srcinfo_to_spec` (`add.rs:163`) for the requested source only.
  `PlannedPackage` (`add.rs:70`) carries the value for the requested package,
  and `persist_plan` (`add.rs:511`) writes it as `true` or `false` through
  `settings::write` in its transaction. The package's first version check
  then resolves the same access from its own row, which matches the entry
  that the add cached.
- **Under a pin.** A request whose value contradicts `PARSE_NETWORK` is
  refused with a 400 that names the variable, before anything is fetched or
  parsed. Ignoring it would be wrong in both directions: an `allow` would
  fail later on a missing version with the cause one step removed, and a
  `deny` would have the server run, with the network, a PKGBUILD that the
  request said must not have it. A value that agrees with the pin is accepted
  and stored, and takes effect if the pin goes. This is stricter than a
  settings write under a pin, which is stored and not in effect, because an
  add acts on the value at once.
- **Already tracked.** An add that finds the package tracked
  (`finalize_package_add`, `add.rs:206`) stores nothing, as it changes
  nothing else about the package.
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
  (`aurcache-cli/src/packages.rs:149`), and is refused with more than one
  package.
- **Error text.** The message from `explain_network_need`
  (`pkgbuild.rs:324`) names the per-package way first: the flag for a source
  being added, the package's setting for a tracked one.
- **Compatibility.** The field only travels in a request. A server without it
  ignores it, so an `allow` fails as the add does today and a `deny` is not
  honoured; a client without it never sends it. No response carries
  `NetworkAccess`: settings responses keep `parse_network` as a boolean
  entry. If a response ever did, a client older than the field would skip it
  as an unknown field, and the enum's two values leave nothing for a newer
  server to send that an older client cannot read.
- **Scope of the field.** It is about the network during the server's parse
  and nothing else. A later design for per-package grants at build time
  (`sandbox-attempt-awareness.md`, section 6) may fold it into a broader
  structure.

### Dependencies

`plan_dependency_recursive` (`add.rs:363`) parses each planned dependency
under `ParseScope::Server`, whatever the request said. The request's value is
given for a PKGBUILD that the user is looking at; the dependencies are found by
walking the graph, and the user has seen none of them.

This costs little. A dependency is always an AUR source, and the AUR requires
a `.SRCINFO`, so its PKGBUILD only runs when that `.SRCINFO` does not parse.
For the dependency that still needs the network, the add fails with that
dependency's parse error. The way through is to add the dependency first, on
its own, with `allow`: the plan then finds it tracked
(`package_exists`, `add.rs:137`) and does not parse it.

### A denied package on a permissive server

The second way to run an instance, checked end to end:

- **The add.** The request carries `deny`; the source is parsed under
  `Requested(Deny)` and `false` is stored with the row. The preview before it
  had no network either.
- **Later parses.** The version check, an update, a patch edit, the job's
  description and the archive all pass `ParseScope::Package(id)`, which
  resolves the package's own `false` above the Settings page value and above
  `PARSE_NETWORK_DEFAULT`. Only the pin `PARSE_NETWORK=true` overrides it,
  which is what a pin is for.
- **The cache.** An entry whose PKGBUILD was sourced with the network has
  `sourced: Some(Allow)` and does not serve a `Deny` request; the source is
  parsed again without the network and the entry replaced. An entry that a
  `.SRCINFO` answered serves both, since nothing ran.
- **Its dependencies** are planned under the server-wide value, so here with
  the network allowed. That is acceptable: `deny` is a judgement about one
  PKGBUILD, not about what it depends on, and an AUR dependency's PKGBUILD is
  only sourced when its `.SRCINFO` does not parse. A dependency that is
  itself known to be risky is added first, with `deny`, as one that needs
  `allow` is.

### Two packages on one source

`SourceData::cache_key` (`aurcache-common/src/source.rs:244`) identifies the
source, not the package. Two rows share a git source only when its pkgbase
changed between two adds (a rename upstream, or a patch that renames it); AUR
rows do not share one. If two such packages disagree on the setting, each
lookup is served under its own value: the entry is rebuilt whenever the other
package was the last to use it. That is slow and correct, and a package that
does not allow the network never has a networked parse run for it.

### Trust, UI and the activity log

There are no roles today: whoever can sign in can already change the
server-wide value, so the package value is open to the same people. Once
roles exist, only administrators set `parse_network`:
server-wide, for a package (on a fork too), and through an add request, which
is refused for a member when it carries `parse_network` at all. The parse runs
on the server host, so the setting joins the per-package settings that
only administrators may set (`persistent_builddir`, `makepkg_conf`, `pacman_conf`,
`build_ssh_key`). Until then, `PARSE_NETWORK=false` is the control that no
signed-in user can lift.

What `allow` grants should be stated where it is given: the PKGBUILD's top level runs on
the server host with that host's network position, at every version check,
and its content can change with any upstream commit. The rest of the parse
profile is unchanged (no server state, no secrets in the environment, no
writes, 60 s).

- **Package config screen** (`frontend-rs/src/screens/package/config.rs:115`):
  a toggle beside "Persist build dir", from the same component made generic
  over the boolean setting. It shows where the value comes from and offers
  Reset for a package override, which together are the same three states.
- **Add wizard** (`frontend-rs/src/screens/package_add.rs`): a three-way
  choice on a queued source, "Network while parsing": "Server default
  (denied)", "Allow", "Deny". The first is selected, and names the value that
  the server-wide entry of `GET /settings` resolves to, so the user sees what
  inheriting means today. The sentence above is the help text of "Allow". A
  source with "Allow" or "Deny" is sent through `POST /package`
  (`frontend-rs/src/progress.rs:555`), as a source with edits already is.
  Under a pin the choice is shown locked on the pinned value.
- **Settings page**: the description of the server-wide toggle
  (`frontend-rs/src/screens/settings.rs:128`) says that it is the default for
  every package.
- **Activity log**: a change on the config screen already records
  `SettingChanged { key, pkg }` (`aurcache-api/src/settings.rs:221`). An add
  that stores a value, `allow` or `deny`, emits the same event beside
  `PackageAdded`, by the same user. No new event.

### Docs

`docs/docs/Configuration/package-parsing.md` describes the package value and
the add flag in place of "a global setting today". Its note that a source that
did parse is not parsed again when the setting changes then holds only for a
source that a `.SRCINFO` answered.
`environment-variables.md` changes as described under the environment.
`design/proposed/sandbox-attempt-awareness.md` already calls `parse_network`
the per-package escape hatch, which this makes true.

## Plan

Each step is one pull request that builds and tests alone.

1. **Pin and default in the environment.** `EnvRole`, `resolve` and
   `env_decides` for a pinning setting, `PARSE_NETWORK_DEFAULT` declared and
   documented, the notes on the Settings page. The setting is still global
   here, so `PARSE_NETWORK` behaves as it does today and only the default
   variable is new. Tests: the pin and the default around a stored server
   value for the key, and the order of
   an `EnvRole::Override` setting unchanged.
2. **Package scope and the store.** `Scope::Package`, `NetworkAccess`,
   `ParseScope`, `sourced` on the snapshot in place of
   `ParseFailure::had_network`, `is_valid_for` applied to successes, the
   narrower fast path in `get_or_fetch`, and every call site passing its
   package. A tracked package can then be allowed through
   `PATCH /package/<pkgbase>/settings/parse_network`. Tests: a package value
   under and without the pin; an entry cached without the network is parsed
   again for a package that allows it, a success cached with the network is
   parsed again for a package that denies it, and a `.SRCINFO`-backed entry
   is served without reading the setting; a preview does not poison a
   tracked package's entry. The existing tests on a changed server-wide
   value keep passing.
3. **Add request.** `AddPackage::parse_network`, the row written in
   `persist_plan`, the refusal under a contradicting pin, the `SettingChanged`
   event, `aurcli pkg add --parse-network allow|deny`, the reworded error.
   Tests in `aurcache-utils/tests/add.rs`: the requested source is parsed
   with the request's value in both directions, its dependencies are not, and
   the stored row matches.
4. **Frontend and docs.** The config-screen toggle, the wizard choice, the
   Settings page wording, the docs pages. Screenshots in the pull request.

## Known limitations

- An `allow` is for a source, not for a reviewed revision: an upstream
  commit can change what the PKGBUILD fetches or runs, and the next version
  check runs it.
- The server image has no `git`, so `allow` does not help a PKGBUILD that
  runs `git ls-remote` there. A native install uses whatever the host has.
- Denying TCP is Landlock's doing and needs Linux 6.7. On a kernel without
  it, every parse can already connect, and the setting changes nothing.
- A dependency that needs the network has to be added by hand first.
- A batch cannot set the value for one of its sources.
- A preview never has the network, so a source that needs `allow` is listed
  under a pkgbase read from the PKGBUILD's text until it is added, and its
  add parses it a second time.
- An add or a bulk add without the field parses its source under the
  server-wide value before it can find the source already tracked, because
  the pkgbase comes from the parse. On a permissive server, adding a denied
  package's source again therefore sources it once with the network. The
  result is discarded and the package's own entry is rebuilt at its next
  lookup.
- A changed value costs each affected source one fetch and parse at its next
  lookup; two packages that share a source and disagree pay it on every
  alternation.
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
- **Dependencies inherit the request's value.** One line in the plan. It would run
  PKGBUILDs that nobody chose with the network, for a case that the AUR's
  `.SRCINFO` requirement makes rare. Not chosen.
- **Tag failures only, as master does.** Keeps the `is_ok()` fast path, so a
  cached success needs no read of the settings. A package that denies the
  network would then be served a success that was parsed with it, and one
  that allows it a success that a preview parsed without it. Not chosen.
- **Drop a source's entry when its package's value is written**, instead of
  tagging. Less code in the store. Wrong after a restart, as described under
  "The cache", and whichever of two packages on one source parses first
  decides for both. Not chosen.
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
