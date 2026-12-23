---
sidebar_position: 4
---

# Pacman Repository

Add the following to your `/etc/pacman.conf` on your target machine to use the repo:

```bash
# nano /etc/pacman.conf
[repo]
SigLevel = Optional TrustAll
Server = http://<server_ip>:8081/$arch
```

8081 is the default; a server that sets `AURCACHE_REPO_PORT` serves the
repository on that port instead.

That stanza is for an instance that does not sign its repository, the
default. One that does is used with `SigLevel = Required`, once its key is
trusted; see [Signing the repository](#signing-the-repository).

## Browse the repository

Open `http://<server_ip>:8081/` in a browser to list architecture directories,
then open one to browse and download its packages and repository databases.
The built-in server hides dot-prefixed files and directories, including staged
uploads and temporary databases, and refuses direct requests for those paths.

## Let the CLI fill it in

`aurcli` is already configured to talk to the instance, and the repository
is the same host on the repository port — so it can print the stanza with
nothing left to substitute:

```bash
$ aurcli repo config
[repo]
SigLevel = Optional TrustAll
Server = http://192.168.1.10:8081/$arch
```

Or have it make the change:

```bash
aurcli repo config --install
sudo pacman -Sy
```

`--install` appends the stanza to `/etc/pacman.conf` and is safe to run twice —
if the repository is already configured it says so and changes nothing. It tries
the write unprivileged first, so running as root, or against a file you own, never
prompts; only a permission error falls back to `sudo`, which asks for your
password on the terminal. `--pacman-conf` points it at a different file, for a
container or a chroot.

Without `--install` the stanza goes to stdout and the instructions to stderr, so
it also appends cleanly by hand:

```bash
aurcli repo config | sudo tee -a /etc/pacman.conf
```

With a token configured, it asks the server how it actually publishes the
repository rather than assuming the default port — a deployment behind a reverse
proxy, on another port (`AURCACHE_REPO_PORT` or `AURCACHE_PUBLIC_URL`), or under
a path is described correctly. The host is still
decided locally, because the server only sees how *it* was reached: a published
address that names a real host is kept, and the `localhost` default is replaced
with the address that works from here.

Without a token it falls back to the configured URL's host on the default port,
8081, so it still works before the instance is otherwise set up. That is a
guess: the CLI cannot see the server's `AURCACHE_REPO_PORT`, and the API URL's
port says nothing about the repository's, so against a server that moved it pass
`--port`. `--offline` forces
that fallback; `--port`, `--name` and `--siglevel` override the result outright.

It also asks whether the repository is signed, which the server answers
without a token too (`GET /api/repo/signing`). If it is, the stanza says
`SigLevel = Required` and the commands to trust the key are printed with it.
`--install` first offers to run them: it shows the key's fingerprint and asks
before adding the key to pacman's keyring and locally signing it (through
`sudo` unless run as root). The fingerprint comes over the same connection as
the key, so compare it with the one the server's Settings page or log shows
before saying yes. Answering no, or running without a terminal to ask on,
prints the commands and writes no new section, since pacman would refuse it
until the key is trusted; pass `--siglevel` to write it regardless. A section
already in `pacman.conf` is left as it is, its `SigLevel` included.

Where nobody is there to answer — a Dockerfile, a provisioning script, CI —
name the key you trust:

```bash
aurcli repo config --install --trust-key <fingerprint>
```

It trusts the key without asking if the server reports that fingerprint (40
hex digits, as the Settings page or the server's log shows them). It refuses
before fetching the key if the server reports another key, does not sign, or
cannot be asked. It also refuses while the server reports that it is still
signing what it published earlier: the stanza would then say
`SigLevel = Optional TrustAll` on the server's word alone, and accept unsigned
packages.
Retry once the server is done, or, for a new section, pass `--siglevel` to
choose the level yourself. A section already in `pacman.conf` keeps its
`SigLevel`, even `Optional TrustAll`: `--trust-key` then only trusts the key,
so set `SigLevel = Required` in that section yourself.

`--yes` answers the prompt without comparing anything: it trusts whatever key
the server reports, and prints the fingerprint for the log. Use it only on a
network you know is safe right now, such as when setting up a machine on your
own LAN. Like `--trust-key`, it refuses a server that cannot be asked. A
server that reports no signing gets an unsigned `SigLevel = Optional TrustAll`
stanza, with no key trusted. A server that reports that it is still signing
what it published earlier gets a `SigLevel = Optional TrustAll` stanza, which
accepts unsigned packages; use `--trust-key`, or pass `--siglevel`, to rule
that out.

However the key is approved, `--install` reads what the server serves with
`gpg --show-keys` first, and adds nothing unless it holds exactly one primary
key and that key has the reported fingerprint; the commands that it prints for
trusting the key by hand check the same. Without that check,
`pacman-key --lsign-key` would trust another key that merely carries the
reported one as a subkey. A served secret key is refused too: a server never
serves one unless its key has leaked.

Before adding the key, `--install` runs `pacman-key --init`. A fresh
`archlinux` container's keyring has no local secret key for `--lsign-key` to
sign with, and `--init` creates one. In a keyring that already has one, it
creates no key; it only adds pacman's default GnuPG options that are missing,
and resets the keyring's permissions.

`--offline` asks nothing, so it writes `SigLevel = Optional TrustAll` and
trusts no key; against a signed repository, trust it by hand
([Turning it on](#turning-it-on)).

While the server has not signed everything clients can install — it is still
signing what it published before, or some package cannot be signed until it
is rebuilt (below) — the stanza says `SigLevel = Optional TrustAll` instead.
Once `aurcli repo config` prints `Required`, set that in your section.

`$arch` is pacman's own variable and is deliberately left unexpanded: one stanza
serves every architecture the instance builds for.

## Signing the repository

With `AURCACHE_SIGN=true`, the server signs:

- every package it publishes, with a detached `<package>.sig` beside it and the
  same signature in its `repo.db` entry (`%PGPSIG%`, as `repo-add
  --include-sigs` writes it);
- `repo.db` and `repo.files`, as `repo.db.sig` and `repo.files.sig` — under
  the repository's name, when `AURCACHE_REPO_NAME` gives it another. Renaming
  a signed repository renames these with its databases.

It signs with one OpenPGP key per instance, which it creates the first time it
starts with signing on, and prints the fingerprint of at every start:

```
Repository signing key fingerprint: 3F2A…
```

The key is ECDSA on the NIST P-384 curve: a primary key that clients trust and
that only certifies, and a subkey under it that does the signing. P-384 is in
the NSA's CNSA 1.0 suite; 256-bit curves and EdDSA (Ed25519) are in neither of
its suites. Workers hold no key; the server signs what they upload, as it
publishes it.

**What a signature means.** "This AURCache instance published this file" — not
"this package is safe". AURCache builds whatever the PKGBUILD says, on any
worker you approved, and signs the result; approving workers and choosing
packages remain the decisions that matter. What signing protects against is
everything between the server and a client: a repository served over plain
HTTP, a proxy or mirror in the way, someone who can write to the served
directory without running the server, and a stale or swapped `repo.db`.

### Turning it on

1. Set `AURCACHE_SIGN=true` on the server and restart it.
2. On every client, trust the key: `aurcli repo config --install` (with
   `--trust-key <fingerprint>` in a script), or by hand, with the fingerprint
   that the server logs or the Settings page shows. The first command adds the
   key only if the server serves that key and no other (see
   [Let the CLI fill it in](#let-the-cli-fill-it-in)), and leaves
   `aurcache-key.asc` in the current directory:

   ```bash
   curl -fsSL http://<server_ip>:8080/api/repo/key -o aurcache-key.asc &&
     gpg --show-keys --with-colons aurcache-key.asc |
     awk -F: -v f=<fingerprint> '/^pub:/{n++;p=1} /^sub:/{p=0} /^(sec|ssb):/{s=1}
       p&&/^fpr:/{ok=toupper($10)==toupper(f);p=0} END{exit !(n==1&&ok&&!s)}' &&
     sudo pacman-key --add aurcache-key.asc &&
     sudo pacman-key --lsign-key <fingerprint>
   ```

3. Once the server has signed what it published before (below:
   `backfilling` is `false`), set `SigLevel = Required` on the clients.

:::warning Trust the key on clients right away
pacman checks every signature it finds, even under `SigLevel = Optional`, the
stanza above included. From the moment the server signs, a client that does
not trust the key refuses the repository with `key "<fingerprint>" is
unknown`. That fingerprint is the signing subkey's, not the primary key's
the server logs and the Settings page shows: adding and trusting the key as
above takes care of both. Clients set to `SigLevel = Never` ignore signatures
and are not affected.
:::

Packages published before signing was turned on — or signed by another key —
are signed in the background after the server starts, a batch at a time,
without holding up publishing. Until that has finished, the Settings page
and `GET /api/repo/signing` say so (`backfilling`), and `aurcli repo config`
keeps `SigLevel = Optional TrustAll`: a client requiring
signatures would refuse the packages not yet signed. Whatever cannot be
signed yet is retried later and reported in the **Logs** page. Some packages
the repository lists cannot be signed at all, and are reported there at every
attempt; rebuilding one publishes it again, signed:

- one no longer on disk, or not the file its entry describes, does not hold
  the rest up: no client can install it either;
- one clients can still install where signatures are optional — its entry
  has no checksum to check the file against, or it is a package the server
  cannot read, in a compression it does not support — keeps the repository
  `backfilling` until it is rebuilt, since a client requiring signatures
  refuses it.

### The key

It is kept as `signing-key.asc` in the CA directory (`AURCACHE_CA_DIR`,
`./data/ca` by default), readable by the server's user only. Back it up with
the CA, or in a dump with secrets: losing it means a new key, which every
client has to trust again.

:::warning Keep the key out of the repository directory
A container whose only volume is the repository, as a 0.5 compose file has
it, keeps the CA inside the repository, as `repo/.ca` — and the signing key
with it. AURCache's own file server never serves it, but whatever else serves,
mirrors or syncs that directory hands out the key with the packages, and with
it the power to sign anything clients will install. The server warns at every
start when its key is inside the repository. Move it out: put the CA directory
on a volume of its own, which the server moves the CA to at its next start
([Hybrid image](../workers/hybrid.md#migrating)), or supply the key from
elsewhere with `AURCACHE_SIGNING_KEY_FILE`.
:::

- `AURCACHE_SIGNING_KEY_FILE` points at a key you supply instead — a Docker
  secret, a separate mount. The server reads it and never writes it. It may be
  armored or binary, and needs exactly one current signing subkey, or a
  primary key that signs: a key exported with `gpg --export-secret-keys`
  works, certifications by others included, and so does one exported with
  `gpg --export-secret-subkeys`, its primary key kept offline. Expired
  subkeys alongside are fine. A key with several current signing subkeys is
  refused: export only the one to sign with (`gpg --export-secret-subkeys
  <subkey fingerprint>!`, the `!` included). A server that does not sign
  says so when either variable is set. Prefer an ECDSA P-384 key, as the
  server generates (`gpg --quick-gen-key "<user ID>" nistp384 cert never`
  and `gpg --quick-add-key <fingerprint> nistp384 sign never`). Other keys
  sign too, and the server warns once at every start about a weak one,
  pointing to [Replacing the key](#replacing-the-key): the primary key when
  it is EdDSA (Ed25519, Ed448), DSA, ECDSA on a curve other than P-384 or
  P-521, or RSA under 3072 bits, none of which the NSA accepts; otherwise the
  key that signs, when it is one of those or RSA of any size: the RSA
  implementation that signs with it has a known timing side channel
  ([RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071)).
- **Expiry.** A signing subkey stops signing when it expires or when its
  primary key does, whichever comes first: pacman takes every signature
  under an expired primary key for an expired one, the subkeys' included,
  and `gpg --quick-gen-key` gives a primary key three years by default. The
  server says when its key stops signing at every start, and warns — in its
  log and in the activity log — once that is within **30 days**, at a start
  or while it runs, naming the key to extend. It refuses
  to start only with a key that has stopped signing already, or whose primary
  key is revoked. A server that runs on past the expiry stops signing, and
  since every write of the databases is signed, every repository change
  fails — publishing, removing a package, a restore, the signing backfill —
  until it is restarted with a key that signs. Extending the subkey or the
  primary key (`gpg --quick-set-expire`) changes the public key, and pacman
  checks a signature against the key as it imported it: give the server the
  extended key's file and restart it, then have every client import the key
  again *before* the old expiry (the first command under
  [Turning it on](#turning-it-on)) — the server serves
  the key it loaded, and the copy clients hold verifies what it signs until
  the old expiry.
- Some unprotected Ed25519 keys GnuPG exports — about one in 256 — are
  refused with a message saying the library the server reads keys with
  refuses their checksum: GnuPG wrote the secret in a form the OpenPGP
  standard does not allow, which that library, rPGP, refuses
  ([rPGP #901](https://github.com/rpgp/rpgp/issues/901)). A damaged key file
  is refused with the same message. Lock the key with a
  passphrase (`gpg --passwd <fingerprint>`), export it again and give the
  server the passphrase (below): the locked copy is read. If it is refused
  too, the file is damaged: restore the key from a backup.
- `AURCACHE_SIGNING_KEY_PASSPHRASE_FILE` names a file holding a passphrase:
  a key the server creates is locked with it, and a supplied one unlocked
  with it. It protects a copy of the key file — a backup, a volume snapshot —
  from whoever does not also have the passphrase file. It cannot protect the
  key from someone who can read both, which the server has to do to sign at
  all.
- A supplied key file and the passphrase file are private: a
  [PKGBUILD parse](./package-parsing.md) cannot read them. In the images, the
  sandbox refuses every parse while one of them is open to other users. Keep
  both `0600` or `0400`. For a Docker secret, set the mode on the host file:
  Docker Compose ignores a secret's `mode` outside Swarm. For a Kubernetes
  secret, set `defaultMode: 0400`.
- A [dump taken with secrets](../cli/maintenance.md) carries the key file as
  stored — locked if it is, never with its passphrase — and a restore that
  takes secrets puts it in place, keeping the old file beside it. The server
  signs with it from its next start; clients that do not trust it yet must
  then, as above. A supplied key is never replaced. Keep such a dump as you
  would the key: a client that trusts it installs whatever it signs.
- The public key is served without authentication at `GET /api/repo/key`.
  Publishing it on a keyserver is your call, and cannot be undone:
  `curl -fsSL …/api/repo/key | gpg --import` then
  `gpg --keyserver keyserver.ubuntu.com --send-keys <fingerprint>`.

### Disabling signing

1. Set `AURCACHE_SIGN=false` on the server. Then restart the server. When it
   starts, it removes the signatures of the databases. From then on, it
   writes the databases unsigned.
2. On each client that sets `SigLevel = Required` for the repository, set
   `SigLevel = Optional TrustAll` again.
3. On each client, delete the copies of the database signatures that pacman
   keeps. Otherwise pacman checks the new database against them, and refuses
   it. Then download the databases again:
   `sudo rm -f "$(pacman-conf DBPath)/sync/<repo>.db.sig" "$(pacman-conf DBPath)/sync/<repo>.files.sig" && sudo pacman -Syy`.

Replace `<repo>` with the name of the repository: `repo`, unless
`AURCACHE_REPO_NAME` gives another.

A package that the server published before keeps its signature while it
stays published. When the server publishes the package again, the new file
has no signature. When the new file has the same name as the old one, the
server also removes the old signature.

pacman checks every signature that it finds, also when signatures are
optional. Thus a client that does not trust the key refuses each package that
is still signed. On such a client, trust the key. You can also set
`SigLevel = Never` until the server publishes each package again.

### Replacing the key

Rotating the key while the server runs is not supported yet; replacing it
takes a restart. Note the old key's fingerprint first, from the Settings page
or `GET /api/repo/signing`: both keys carry the same user ID. From its next
start, the server signs everything again with the new key, and a client
refuses the repository until it has imported and trusted that key, as in
[Turning it on](#turning-it-on).

- **A key that the server generated**: move `signing-key.asc` out of the CA
  directory, unset `AURCACHE_SIGNING_KEY_FILE` if it names the old key,
  and restart the server, which generates a new ECDSA P-384 key as it did at
  its first start. Destroy the old file, or keep it offline, never
  where the server or the repository serves it: clients still trust it.
- **A key made elsewhere**, which spares clients the gap that a generated
  key leaves: make it with the two `gpg` commands [above](#the-key) and give
  clients its public half (`gpg --armor --export <fingerprint>`, never the
  secret key file). Then point `AURCACHE_SIGNING_KEY_FILE` at its secret
  (`gpg --export-secret-keys <fingerprint>`), or put the secret in place of
  `signing-key.asc`, readable only by the server's user, and restart. Lock
  it with the passphrase that `AURCACHE_SIGNING_KEY_PASSPHRASE_FILE` holds,
  or with none if that is unset: the server refuses to start with a key that
  it cannot unlock.

Then stop trusting the old key: pacman accepts a signature by any key that it
trusts, so until clients stop trusting it, a package or database that it
signs, forged or replayed, still installs. Wait until the server has signed
everything again with the new key — the Settings page says every package is
signed, and `GET /api/repo/signing` reports `"backfilling": false` — then run
`sudo pacman-key --delete <old fingerprint>` on every client, then
`sudo pacman -Sy`: the databases that pacman cached are signed by the old
key. Not before: a client that no longer trusts the old key refuses whatever
is still signed only by it. A [dump taken with secrets](../cli/maintenance.md)
before the replacement still holds the old key, and restoring it brings that
key back, which clients that have deleted it refuse.

### Limits

- A database and its signature are two files, replaced one right after the
  other. A client that downloads `repo.db` while a build is being published can
  get the new database and the old signature; that one `pacman -Sy` fails, and
  the next succeeds. `repo-add` has the same window.
- Workers still install dependencies from this repository without checking
  signatures.
