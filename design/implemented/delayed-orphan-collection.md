# Delayed collection of orphaned dependencies

Status: **Implemented**; the frontend badge is left out on purpose, for a
follow-up · Last updated: 2026-12-18

A dependency-only package that nothing needs any more used to be deleted at
once: rows, build history, its `repo.db` entry and its checkout. That is
wasteful when the need comes back soon, or when the change that dropped it
was a mistake. Turning `--nocheck` on for `pcl` drops its edge to
`gtest-src`, so `gtest-src` was deleted; turning `--nocheck` off again an
hour later added it from the AUR again and rebuilt it from scratch.
A patch edit that is reverted did the same, and so did an upstream update
that drops a dependency and the next one that restores it.

This doc keeps an orphaned dependency for a grace period, and deletes it
only if nothing has needed it again by the end, so that such a change can be
undone without a rebuild.

Clients that fetched `repo.db` shortly before a removal are already
covered: a removed package's files are retired, not deleted, and stay
downloadable for `RETIRED_PACKAGE_GRACE` (default `1d`), for a `pkg rm` as
for an orphan. The delay here is about the package itself, not its files.

---

## Behaviour

- **Orphaning marks, it doesn't delete.** When a change to the graph leaves
  a dependency-only package reachable from no directly requested package,
  the package gets an `orphaned_at` time instead of being deleted. That
  covers an update, a resync or an edit dropping an edge, replacing a
  dependency, and a restore. A package already marked keeps its first time:
  its grace runs from when it was first dropped.
- **Needing it again is free.** Resolution already prefers a tracked
  package, so a package that declares the name again links to the kept one:
  no AUR fetch and no new build. The mark is cleared, on it and on
  everything it reaches.
- **A sweep deletes what stayed orphaned.** A scheduler job, like the
  retired-package sweep, runs at start and then every hour at most. It
  deletes the packages orphaned for longer than `ORPHAN_GRACE` (default
  `1d`) that nothing staying reaches, in one `package_delete`, which is what
  lets a chain or a cycle go together. `ORPHAN_GRACE=0` deletes an orphan at
  the next pass, within a minute. Each deletion is a `PackageDeleted` entry
  in the activity log, with no user; a failed pass is an `OrphanSweepFailed`
  entry, and the next pass tries again.
- **Explicit removal stays immediate.** A removal deletes what nothing else
  needs right away: the user asked for it to go. That is `pkg rm`, the UI's
  Remove, and the UI's Replace & remove, which points each dependent of a
  dependency-only package elsewhere and then removes the package the same
  way. Its files still stay downloadable for `RETIRED_PACKAGE_GRACE`. What an
  orphan in its grace still reaches is marked instead, from the removal
  unless it already has a mark, which it keeps; the sweep deletes it once
  that grace is over and nothing staying needs it. Only orphaning as a side
  effect of a graph change is delayed.
- **Orphans are not auto-updated** while they wait: auto-update skips
  packages with `orphaned_at` set. A build that an orphan already has
  pending stays as it is, and one that is needed again while out of date is
  queued by its dependent's update, like any other unsatisfied dependency.
  The scan that queues builds for packages with none, at startup and after
  a restore, does not skip orphans. An orphan that a graph change made
  almost always has a build; one that a restore left gets its first, so
  that a package that takes it back later does not wait for a build that
  nothing queues.
- **It stays in the repository meanwhile.** Its packages stay in `repo.db`
  until the sweep deletes them, then go through `Repository` like any
  removal, so `RETIRED_PACKAGE_GRACE` still applies to the files.

## Implementation

- **Schema:** a nullable `packages.orphaned_at` (Unix seconds), added by
  `m20261218_000000_orphaned_at` through sea-query.
- **`package::orphans`** holds the rules, over a `Graph` read once (every
  package's id, requested flag and mark, and every dependency link):
  - `take_back` clears the mark on every marked package that a requested
    package reaches. It is the only clearing rule, and it is transitive.
  - `mark` sets the mark on packages that have none.
  - `Graph::unheld` keeps, of a set of packages that are to go, those that
    no package outside the set reaches. That part is closed under its
    dependents, so `package_delete` accepts it whole.
- **`live_check`** applies `take_back` first, then collects what `from`
  reaches and neither a requested package nor `hold` needs.
  `Collect::Delayed` marks all of it; update, resync, edit, replace and
  restore pass it. `Collect::Now`, from `package_remove`, marks all of it
  too, then deletes the part that no orphan reaches
  (`Graph::unheld_by_orphans`), so that an orphan in its grace that shares
  a dependency with the removed package never makes `package_delete`
  refuse the removal. An unmarked package that nothing needs, such as a
  leaked cycle, is not counted: when it still depends on the removed
  package, `package_delete` refuses the removal, as it refuses one that
  something needs. The rest stays marked, the removed package too when
  such an orphan needs it. When the delete fails, the sweep deletes the
  marked packages later. `hold` takes nothing back: updating an orphan by hand
  does not make it needed.
- **Taking back:** every path that links a package or requests it ends in a
  `take_back`, except the 0.5 dependency backfill, which makes no marks, and
  a restore with an unresolved package (see Dumps). Update, resync, edit and replace do through their
  `live_check`, which runs even when the change dropped nothing; a restore
  through the `live_check` after its last pass; an add, which runs no
  `live_check`, with one `take_back` after it commits, best effort. Deletion
  never relies on that being timely: the sweep applies `take_back` to the
  graph that it then deletes from, and `package_delete` refuses a package
  that is directly requested or that something outside its set needs.
- **Sweep:** `orphans::sweep`, started by `aurcache-scheduler/src/orphans.rs`.
  `ORPHAN_GRACE` is in `server_env` and the environment-variables doc, read
  like `RETIRED_PACKAGE_GRACE`; both sweeps share the interval rule,
  `grace / 2` clamped to 1 min–1 h. One pass:
  1. `take_back`.
  2. What orphans reach and no requested package does is marked, from now.
     A path that links an orphan's own dependencies, such as updating the
     orphan by hand, marks nothing; without this they would be left behind,
     unmarked and unneeded, once the orphan goes.
  3. The orphans past their grace are deleted, except what a staying
     package reaches: an orphan still within its grace, or an unmarked
     package, keeps what it needs. The delete is one `package_delete`,
     which checks before its transaction and again inside it that no
     package in the set is directly requested and that nothing outside the
     set depends on one. The set is closed under its dependents, so a
     package that an add requested or linked since the pass read the graph
     makes it refuse the whole set, and the next pass decides again.
     Whether a package is still marked needs no check of its own: only
     being needed clears a mark.
- **API:** `orphaned_at` is an optional field of `ExtendedPackage` in
  `aurcache-common`, and `aurcli pkg get` prints it. The web UI does not
  show it yet; a badge ("unused since …, removed after …") is the
  follow-up.
- **Dumps:** `orphaned_at` isn't authored state and isn't dumped. A restore
  runs `live_check` with `Collect::Delayed` on what it restored, which marks
  orphans again with the restore time, and takes back what the restore made
  needed. When some package could not be resolved, it marks nothing: what
  that package needs can seem unneeded. The sweep still takes back what the
  restore made needed.

## Known limitations

- The sweep's delete waits for the repository lock after the pass has read
  the graph. An add that requests one of its packages, or links one, and
  commits before the delete's transaction makes the pass refuse its whole
  set. What is left is the race that a `pkg rm` already has with an add
  that commits after the delete: one that found the package just before
  and requests or links it fails, and can be run again. A restore has the
  same window, longer: an expired orphan that a restored package links in
  the last pass can be swept before it, and the restore then adds it from
  the AUR again.
- `Graph::load` and the `UPDATE` that follows it are not atomic, so a
  concurrent change can make either act on a stale graph:
  - A package that the change makes needed can be marked anyway. It stays
    marked, and auto-update skips it, until the next sweep takes it back.
  - An orphan can lose its mark for good: `take_back` picks it while a
    requested package reaches it, a concurrent change drops that edge,
    which leaves the existing mark, and then the clear runs. It is then
    unneeded and never marked, like the leak below.
  - The sweep's delete also uses the graph that the pass read before it
    waited for the lock. An orphan that is taken back and dropped again in
    that wait gets a new mark, but the sweep deletes it under its old one.
    A dependency that an update links to an expired orphan in that wait is
    not marked when the orphan goes, and it is then never marked.
- A `live_check` that fails after its change committed leaves what the
  change orphaned unmarked, and so never collected unless an orphan
  reaches it. Such a package also keeps what it reaches, marked or not.
  An edit's and a restore's final one are best effort and only logged; an
  update's or a replacement's fails the request. An orphan that it would
  have taken back stays marked until the next sweep, as it does when an
  add's best-effort `take_back` fails.
- The sweep deletes every expired orphan in one `package_delete`. One
  that fails to delete on every pass keeps the others too, and each pass
  logs `OrphanSweepFailed`.
- A restore under the default `--on-existing skip` leaves an existing row
  alone, so when the dump lists a package as directly requested and the
  instance has it as an orphan, it stays marked and is deleted after its
  grace. Requesting it would change a row that the policy promises not to
  touch; `pkg add` takes it back, as does `--on-existing overwrite`.
- A restore with an unresolved package marks nothing, but a package that was
  already marked before it keeps its mark. If the unresolved package needs
  it, the sweep can delete it once its grace is over, and a later restore
  that resolves the package adds it from the AUR again.
- An orphan keeps its package names for the grace, like any tracked
  package: adding or refreshing another pkgbase that builds one of them is
  refused until the orphan is deleted, by the sweep or by a `pkg rm` when
  no other orphan needs it. The refusal says that it is an orphaned
  dependency, deleted once its grace period is over and no other package
  needs it.
- The grace is per instance, not per package.

## Decisions

1. **Default grace: `1d`**, configurable through `ORPHAN_GRACE`. It matches
   `RETIRED_PACKAGE_GRACE`, and is enough to notice and undo a mistaken
   change.
2. **Explicit removal stays immediate**, from the CLI and the UI alike. The
   guarantee that clients need, files that a recently fetched `repo.db`
   lists, already holds through `RETIRED_PACKAGE_GRACE`. The UI's Replace &
   remove ends with that removal rather than relying on its last edit,
   which only marks the package.
3. **Orphans are not auto-updated** while they wait.
4. **A restore marks rather than deletes.** What a dump carries and nothing
   needs was most likely an orphan waiting when the dump was taken, or a
   dependency whose dependent did not restore; either is better kept for
   the grace than deleted at once.
5. **The sweep marks only what orphans reach**, not everything that no
   requested package reaches. The broader rule would also heal the leaks
   above, but it would mark rows that are inserted before they are linked:
   a restore commits its rows in one pass and links them package by package
   in a later one, a replacement is inserted before the edge is moved onto
   it, and an update inserts new dependencies before it writes its edges.
   Under a short grace, the sweep would then delete them mid-change.

## Alternatives

- **Keep check-only edges and ignore them under `--nocheck`.** Edges get a
  kind, and readiness checks skip check edges for a dependent built with
  `--nocheck`. Toggling never deletes, but the checkdepend keeps being
  built and updated while unused, and every readiness query (queueing,
  promotion, the startup scan) has to know the dependent's flags. More
  code, and it covers `--nocheck` only, not reverted patches or upstream
  churn.
- **Don't collect on a flag edit.** A few lines, but the orphan is then
  never collected: later updates only collect what they drop, and it's
  already dropped.
- **Delay in memory.** No migration, but a restart forgets the pending
  deletions, so orphans leak; and nothing can show the user what is
  waiting to go.
- **Delay `pkg rm` too.** The sweep would be the only caller of
  `package_delete`, which saves about 150 lines. But adding a removed
  package again within the grace would take back the old row, with its old
  source, platforms and flags, so removing and adding again would no longer
  start from a clean package. A removed package's queued builds would also
  still run and be published until the sweep deletes them.
