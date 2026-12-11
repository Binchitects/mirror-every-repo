# Operator guide

This guide takes you from nothing to a working mirror across an air gap, then covers day-to-day operation. For what is and is not built, see [STATUS.md](STATUS.md).

- [Concepts](#concepts)
- [Install](#install)
- [Pair the two sides](#pair-the-two-sides)
- [Mirror content on the collector](#mirror-content-on-the-collector)
- [Carry bundles across](#carry-bundles-across)
- [Review, approve, publish](#review-approve-publish)
- [Serve clients](#serve-clients)
- [Access control](#access-control)
- [Day-to-day operation](#day-to-day-operation)
- [Troubleshooting](#troubleshooting)

## Concepts

| Term | Meaning |
|---|---|
| **collector** | The host on the internet side. Mirrors upstreams and produces bundles. |
| **vault** | The host inside the air gap. Imports bundles and serves clients. |
| **repo** | One repository of one format (`apt`, `rpm`, `pypi`, `npm`, `nuget`, `maven`, `cargo`, `go`, `helm`, `oci`, `raw`). |
| **snapshot** | An immutable state of a repo, numbered per repo. Clients only ever see one whole snapshot. |
| **bundle** | A signed file set holding what changed in all repos since the previous bundle. Numbered per channel. |
| **channel** | One collector-to-vault stream of bundles. The default channel is enough unless one collector feeds several vaults. |
| **wishlist** | What clients asked the vault for and did not get. |

Both sides run the same binary, `mer`, and keep everything in one data directory (`/data` in the container).

## Install

### With the installer

On each machine, as root:

```bash
# collector (internet side)
curl -fsSL https://github.com/Binchitects/mirror-every-repo/releases/latest/download/install.sh | bash -s -- collector

# vault (inside the air gap): carry install.sh and the release archive across first
tar -xzf mer-v1.5.0-linux-x86_64.tar.gz
bash install.sh vault --binary mer-v1.5.0-linux-x86_64/mer --trust <collector public key>
```

What it sets up:

| | Collector | Vault |
|---|---|---|
| Program | `/usr/local/lib/mer/mer`, and `/usr/local/bin/mer`, which runs it as the `mer` user (`sudo mer status`) | the same |
| Data | `/var/lib/mer` | `/var/lib/mer` |
| Keys | bundle signing key and apt site key in `/var/lib/mer/keys` (its public key is printed) | trust file `/var/lib/mer/trust.txt` from `--trust` |
| TLS | | a self-signed certificate in `/etc/mer/tls` (or yours, with `--tls-cert` and `--tls-key`) |
| Service | `mer-sync.timer` runs `/etc/mer/sync.sh` daily: edit it to say what to mirror | `mer-vault.service` (`mer serve` on port 8443) |
| First login | | user `admin`, password printed once and kept in `/etc/mer/admin-password` until you delete it |

Options: `--version` picks a release, `--listen` and `--admin-listen` set the vault's addresses, `--public-url` the address package clients use, which the panel's client setup writes into every line (`--hostname` implies `https://<name>:<port of --listen>`; with neither, the panel uses the address it is opened at, or says it is guessing; a re-run keeps the one set before), `--no-tls` serves plain HTTP, `--data` moves the data directory, `--no-start` installs without starting. Running the installer again upgrades the program and keeps everything else. `--uninstall` removes the program and services; add `--purge` to delete the data and keys too.

Exports are written to `/var/lib/mer/outbox`, because the service user cannot write to a disk mounted by root: `sudo mer export media --seq 1 --out /var/lib/mer/outbox/b1`, then copy `b1` to the disk.

The collector honours `HTTPS_PROXY` and `NO_PROXY`; for the timer, add them to `mer-sync.service` with `systemctl edit mer-sync`.

### With the container image

One image serves both sides; `MER_ROLE` says which. Its default command, `mer run`, makes whatever is missing under `/data` on the first start and then serves package clients on port 8443 and the web panel, with jobs, on port 9443:

```bash
docker pull ghcr.io/binchitects/mirror-every-repo:latest
```

Collector, with the first administrator's password in a file (readable by user id 10001). Create the file before the first start: if it is missing on the host, Docker mounts an empty directory in its place and the start fails with `Is a directory`.

```bash
docker run -d --name mer-collector --restart unless-stopped --hostname collector \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -e MER_ROLE=collector -e MER_ADMIN_PASSWORD_FILE=/run/secrets/admin \
  -v /etc/mer/admin-password:/run/secrets/admin:ro \
  -v mer-data:/data -v /mnt/usb:/media -p 9443:9443 \
  ghcr.io/binchitects/mirror-every-repo:latest
docker logs mer-collector
```

Vault, trusting the collector's key, with no password file:

```bash
docker run -d --name mer-vault --restart unless-stopped --hostname vault \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -e MER_ROLE=vault -e MER_PUBLIC_URL=https://vault:8443 -e MER_TRUST_KEYS=<collector public key> \
  -v mer-data:/data -v /mnt/usb:/media -p 8443:8443 -p 127.0.0.1:9443:9443 \
  ghcr.io/binchitects/mirror-every-repo:latest
docker logs mer-vault          # the setup token
```

What `mer run` does at each start:

| | Collector | Vault |
|---|---|---|
| Database | made in `/data` if missing | the same |
| Role | written to `/data/role` on the first start; a later start with the other `MER_ROLE` is refused (data from before that file: a directory with sealed bundles is a collector's, one with imported bundles a vault's). To change it on purpose, write the new role into `/data/role` | the same |
| Keys | bundle signing key `/data/keys/bundle.key` and apt site key `/data/keys/gnupg` made if missing (`MER_BUNDLE_KEY` and `MER_APT_GNUPGHOME` name others; `/keys/bundle.key` and `/keys/gnupg` are used when only they exist, as in release 1.4.0's image); the bundle public key is printed at each start, the apt key's public part is written to `/data/keys/site.asc`. Once a bundle was sealed, a missing bundle key stops the start instead of being made again (vaults would refuse what a new key signs), and so does a missing apt key once an apt repository exists; `MER_NEW_KEYS=true` makes new ones anyway | `/data/trust.txt` written from `MER_TRUST_KEYS` (hex keys, comma-separated, with `MER_TRUST_THRESHOLD`) or copied from a mounted `MER_TRUST_FILE`. Either is written over `trust.txt` at each start, so change keys there, not with `mer key trust`. With neither, the vault starts anyway and prints how to add a key: `docker exec mer-vault mer key trust /data/trust.txt <key>` works without a restart |
| TLS | a self-signed certificate in `/data/tls` (ECDSA, ten years) for `localhost`, the host name, the host of `MER_PUBLIC_URL`, `MER_TLS_NAMES` (comma-separated) and the loopback addresses; its fingerprint is printed. It is made once: when `MER_PUBLIC_URL` or `MER_TLS_NAMES` later name a host it lacks, the log warns, and clients that use that name refuse it. Delete `/data/tls` to make a new one (clients must then trust the new file). Give your own with `MER_TLS_CERT` and `MER_TLS_KEY`, or set `MER_PLAIN_HTTP=true` behind a TLS proxy, with `MER_TRUSTED_PROXIES` naming it (see [Limits](#limits)) | the same |
| First administrator | `MER_ADMIN_PASSWORD_FILE` (name `MER_ADMIN_USER`, default `admin`), read only while no user exists | the same; without it, a one-time setup token is printed to the log |
| Jobs | files for jobs (exports, imports, lockfiles) in `/media` when a volume is mounted there, else `/data/files`; `MER_FILES` picks another | the same |

There is no default password. Without a password file, the log shows a setup token; open `https://<host>:9443/ui/`, enter it, and choose the administrator's name and password. The token works once and only while no user exists, guesses are limited per client address like sign-ins, and it lives in memory only, so a restart before it is used prints a new one. LDAP sign-in takes the same `MER_LDAP_*` variables as `mer serve`.

Other settings: `MER_LISTEN` and `MER_PANEL_LISTEN` (defaults `0.0.0.0:8443` and `0.0.0.0:9443`), `MER_THREADS`, `MER_MAX_CONNECTIONS`, `MER_MAX_CONNECTIONS_PER_CLIENT`, `MER_TRUSTED_PROXIES`, `MER_QUIET=true` (no line per request); every one is also a flag (`mer run --help`). A variable set to nothing (`MER_PUBLIC_URL=`, as Compose writes `${VAR:-}`) counts as not set. The panel is the same on both sides; `MER_ROLE` sets its title and words its Jobs and Transfers pages. Publish the vault's panel port only on an administration address, as above.

The image runs as user id 10001, works with a read-only root file system and no capabilities (`TMPDIR` is `/data/tmp`, also for `docker exec`), and has a `HEALTHCHECK` (`mer healthcheck` asks each listener that `mer run` or `mer serve` wrote to `/data/listeners` for `/healthz`). Give other long-running commands in the image, such as `mer import diode`, `--no-healthcheck`. `docker stop` ends it cleanly: the first process passes SIGTERM (and SIGINT and SIGHUP, which stop it the same way) on to the server, which finishes requests in progress and writes its counters. If you bind-mount host directories, make them writable by user id 10001. The collector honours `HTTPS_PROXY` and `NO_PROXY`.

`deploy/compose-collector.yml` and `deploy/compose-vault.yml` are the same two set-ups for Docker Compose. `bash deploy/demo-image.sh` builds the image and runs both from it, end to end, through the two panels.

Everything else in this guide is a `mer` command. With the containers above, run one with `docker exec -i mer-vault mer <command>`, or set an alias:

```bash
alias mer='docker exec -i mer-vault mer'
```

Inside the image the data directory is `/data`, and key files belong in `/data/keys`: `mer export seal` and `mer apt sync` find the collector's keys there without options.

The image for the vault has to reach the vault somehow: export it on the collector side with `docker save` and carry it across with your first media transfer.

## Pair the two sides

Pairing is done once, by hand. It gives the vault the collector's public key, and both ends of a diode a shared link key.

With the container image (`mer run`), the collector's key is made on its first start and its public key is in its log (`bundle public key ...`); give it to the vault as `MER_TRUST_KEYS`, or add it with `mer key trust /data/trust.txt <public key>`. Otherwise, by hand.

On the collector:

```text
mer init
mer key gen /data/keys/bundle.key   # prints the public key, a 64-character hex string
```

On the vault:

```text
mer init
mer key trust /data/trust.txt <public key>
```

Read the public key over a second channel (a phone call, a printout) and compare it on both sides. Everything the vault accepts later rests on this one key.

To require two collectors to sign (for example a second person's key), list both keys and set a threshold:

```text
mer key trust /data/trust.txt <key one> <key two> --threshold 2
```

If you use a data diode, create the link key on the collector and carry the file to the vault once:

```text
collector$ mer key link /data/keys/link.key
```

The link key lets the vault ignore every packet that did not come from your collector. Treat it as a secret.

## Mirror content on the collector

Each `sync` command makes the repo equal to what you name, plus dependencies, in a new snapshot. Running it again with the same arguments picks up upstream changes and downloads only what is new. Remove a package from the list and the next snapshot no longer has it.

### apt (Debian, Ubuntu)

```text
mer repo add debian --format apt
mer apt keygen                       # once: the site key your clients will trust
mer apt sync debian --upstream http://deb.debian.org/debian --suite bookworm \
    --package nginx --package postgresql-15
```

- The upstream release signature is checked against `--keyring` (default: the Debian archive keyring in the image). For Ubuntu or another archive, pass its keyring file.
- `--component` and `--arch` are repeatable (defaults `main`, `amd64`). `--recommends` also follows recommended packages.
- The collector generates the indices for the subset and signs them with the site key. Clients trust the site key, not Debian's.
- Use one repo per suite.

### RPM (yum and dnf)

```text
mer repo add rocky --format rpm
mer rpm sync rocky --keyring RPM-GPG-KEY-Rocky-9 \
    --upstream https://dl.rockylinux.org/pub/rocky/9/BaseOS/x86_64/os/ \
    --upstream https://dl.rockylinux.org/pub/rocky/9/AppStream/x86_64/os/ \
    -p tmux -p nginx
```

- `--upstream` is a repository base URL, the directory that holds `repodata/`. Repeat it to merge several repositories into one vault repo, as Enterprise Linux needs for BaseOS and AppStream.
- Requirements are followed through package names, sonames and other provides, file paths (from `filelists`), and rich dependencies (`(a or b)`, `(a if b)`). Weak dependencies (Recommends) are not followed; dnf installs without them when they are missing.
- `--keyring` is the distribution's signing key, armored or binary. `repomd.xml.asc` must verify against it; everything else is checked against `repomd.xml`, so the whole repository traces back to that key. Without `--keyring` the metadata is trusted on TLS alone.
- `--arch` is repeatable (default `x86_64` and `noarch`).
- Clients keep `gpgcheck=1` with the distribution key: packages are upstream's own, signatures included.

### Alpine (apk)

```text
mer repo add alpine --format apk
mer apk sync alpine --keys /etc/apk/keys \
    --upstream https://dl-cdn.alpinelinux.org/alpine/v3.24/main \
    --upstream https://dl-cdn.alpinelinux.org/alpine/v3.24/community \
    -p curl -p nginx --packages-from installed.txt
```

- `--upstream` is a repository as `/etc/apk/repositories` names it. Repeat it for main and community: community packages need main. Each keeps its own path on the vault (`alpine/main`, `alpine/community`).
- `--keys` is a directory of Alpine's keys, as `/etc/apk/keys` on any Alpine machine. Each `APKINDEX.tar.gz` must be signed by one of them, and every package is checked against it, so everything traces back to Alpine's key. Without `--keys`, indexes are trusted on TLS alone.
- What packages need is followed through names, `so:`, `cmd:` and `pc:` capabilities, as apk picks among providers. Packages apk installs by itself (install-if: docs, shell completions, OpenRC services) come along once what they wait for is mirrored.
- The index is Alpine's own, unchanged, still signed by Alpine. Clients need no key from you, and `apk search` shows the whole repository. Installing a package that is not mirrored fails with 404, and the package lands on the vault's wishlist.
- `--packages-from` reads a list of package names, as `apk info` prints them on a client image (or `/etc/apk/world`). Mirror what your images already have, and `apk upgrade` works from the vault too.
- `--arch` is repeatable (default `x86_64`). Each index is a new snapshot when Alpine republishes it, which happens several times a day.

### PyPI

```text
mer repo add pypi --format pypi
mer pypi sync pypi --python 3.12 --python 3.11 -r requests -r "django>=4.2,<5" -r "uvicorn[standard]"
```

- `--python` is the CPython version your machines run; repeat it for several.
- `--arch` (default `x86_64`) and `--libc` (default `manylinux`; add `--libc musllinux` for Alpine) decide which binary wheels are kept.
- `--sdists if-no-wheel` (default) keeps a source archive only when a version has no usable wheel. `always` and `never` are the alternatives.
- One version per project is mirrored: the newest that satisfies everything that asked for it.

### npm

```text
mer repo add npm --format npm
mer npm sync npm -p express -p "lodash@^4.17" -p "@types/node@20"
```

- Dependencies, optional dependencies and non-optional peer dependencies are followed; development dependencies are not.
- Packages built for another operating system or CPU are left out. `--os`, `--cpu` and `--libc` set the target (defaults `linux`, `x64`, `glibc`).

### Composer (PHP)

```text
mer repo add php --format composer
mer composer sync php --php 8.3.14 -p monolog/monolog -p "symfony/console:^7.1" --lockfile composer.lock
```

- `-p` names a package: `monolog/monolog` (newest stable), `"symfony/console:^7.1"` (a constraint, as in `composer.json`), `psr/log@3.0.2` (exactly). Each constraint, the package's own `require` included, resolves to its newest matching stable version on its own; this is not Composer's solver. `--lockfile` mirrors exactly what a `composer.lock` names, dev packages included.
- `--php` is the PHP inside the air gap. Versions whose `require.php` rules it out are left out. Requirements on PHP extensions (`ext-*`) and libraries are not packages and are not mirrored.
- Packagist keeps most archives on GitHub and states no checksum for them, so they are trusted on TLS. The vault's metadata states the SHA-1 of every archive it serves, which Composer checks on download.
- A project locked on a connected machine: copy its `composer.json` and `composer.lock` across and run `composer update` against the vault, not `composer install`. A lock made upstream names GitHub's archives, which `composer install` would try to reach. `composer update` with only the locked versions on the vault keeps them, and writes the vault's addresses into the lock.
- Branches (`dev-main`) are mirrored only from a `composer.lock`. Requirements on virtual packages (`psr/log-implementation`) are reported; name a package that provides them.

### RubyGems

```text
mer repo add gems --format gem
mer gem sync gems --ruby 3.4.1 -g sinatra -g "rails:~> 8.0" --lockfile Gemfile.lock
```

- `-g` names a gem: `rails` (newest release), `"rails:~> 8.0"` (a requirement), `rack@3.2.9` (exactly). Each requirement, the gem's own and those of its dependencies, resolves to its newest matching version on its own; this is not Bundler's solver, so a combination only an older version satisfies is not found. `--lockfile` sidesteps that: exactly what a `Gemfile.lock` names is mirrored.
- `--ruby` is the Ruby inside the air gap. Versions that need another Ruby are left out, as Bundler would leave them out. Without it, any Ruby.
- `--platform` (repeatable) is the platforms to keep besides pure Ruby, as Bundler names them (default `x86_64-linux` and `x86_64-linux-gnu`). Gems with precompiled builds (nokogiri, grpc, google-protobuf) are mirrored for those platforms and in their source form.
- The vault serves the compact index (`/versions`, `/info/<gem>`) of exactly what is mirrored, with upstream's lines unchanged, so `gem install` and Bundler both see only gems they can get. `gem search` and the older Marshal indexes are not offered.
- To make a `Gemfile.lock` on a connected machine for exactly the platforms inside, remove the others: `bundle lock --remove-platform aarch64-linux-gnu ...`.

### NuGet (.NET)

```text
mer repo add nuget --format nuget
mer nuget sync nuget --framework net8.0 -p Serilog.Sinks.Console -p Newtonsoft.Json@13.0.3
```

- `--framework` is the target framework of your projects (`net8.0`, `netstandard2.0`, `net48`); repeat it for several.
- A package without a version means the newest listed stable one. `Id@1.2.3` means that version or the next higher one that exists, which is how NuGet reads a version. `Id@[1.2.3]` means exactly that version.
- Packages a build pulls in implicitly (runtime packs for self-contained publish, analyzers) have to be named.

### Maven (Java, Kotlin, Scala)

```text
mer repo add maven --format maven
# on a connected machine, build your projects once: mvn package -Dmaven.repo.local=/tmp/m2
mer maven sync maven --from-m2 /tmp/m2
mer maven sync maven --from-m2 /tmp/m2 -a com.google.guava:guava:33.3.1-jre
```

- `--from-m2` mirrors exactly what a local repository holds after a build. A Maven build needs plugins (compiler, surefire, jar and their dependencies) as much as libraries, and which ones depends on the Maven version and the project, so this is the most reliable way to make projects build inside the air gap. Build with the same Maven version the air-gapped machines use.
- `-a group:artifact:version` mirrors an artifact with its compile and runtime dependencies, following POMs through parents, properties, dependency management, imported BOMs, exclusions, version ranges and relocations. Test, provided and optional dependencies are left out. `group:artifact` alone means the newest release. Use `group:artifact:ext:classifier:version` for other files.
- Every file is checked against the strongest checksum the upstream repository serves (SHA-512, SHA-256 or SHA-1). The vault adds `.sha1` files and version metadata for what it holds.

### Cargo (Rust)

```text
mer repo add cargo --format cargo
mer cargo sync cargo -c 'serde@1:derive' -c 'tokio@1:full' -c anyhow
mer cargo sync cargo --lockfile path/to/Cargo.lock
```

- A crate without a version means the newest one. `name@1.2` is a Cargo requirement (`^1.2`); `name@=1.2.3` is exactly that version. Features go after a colon: `tokio@1:full,macros`. Default features are always on.
- Each requirement resolves to the newest matching version that is not yanked, as Cargo does. Optional dependencies are mirrored only when an enabled feature turns them on. Build dependencies are followed; development dependencies are not.
- Dependencies for every target platform are mirrored (Windows and macOS ones too), because Cargo resolves for all platforms even when it builds for one, exactly like `cargo vendor`.
- `--lockfile` mirrors the registry packages of a `Cargo.lock` at exactly the versions it names, and checks them against the checksums the lockfile states. Repeat it for several projects. This is the most reliable way to make an existing project build inside the air gap.
- `--rust-version 1.80` passes over versions that declare a newer `rust-version` than the toolchain your machines have, when an older version fits.
- `--index` selects another sparse registry (default crates.io). Crates from crates.io are downloaded from `static.crates.io`, which is allowed automatically.

### Go modules

```text
mer repo add go --format go
mer go sync go -m github.com/spf13/cobra@v1.8.1 -m golang.org/x/text
mer go sync go --gosum path/to/go.sum
mer go sync go --gomod path/to/go.mod
```

- A module without a version means its newest release that is not retracted, as `go get module@latest` picks it.
- Requirements in `go.mod` files are followed through the whole module graph. The `go.mod` of every version in the graph is mirrored (they are small, and `go` reads many of them). Zips are mirrored for the versions a build can select: the newest in the full graph, the newest in the pruned graph that Go 1.17 and later use, and every version a root names.
- `--gosum` mirrors exactly what a project's `go.sum` lists and checks every download against its hashes. This is the most reliable way to make an existing project build inside the air gap. `--gomod` takes a project's `go.mod` and mirrors its requirements with what they need; `replace` directives in it are not followed.
- Every `.zip` and `.mod` is checked against the hash in the Go checksum database (`--sumdb`, default `sum.golang.org`) unless a given `go.sum` has it. For private modules that the checksum database cannot know, pass their `go.sum` and `--no-sumdb`.
- `--proxy` selects another module proxy (default `proxy.golang.org`).

### Helm charts

```text
mer repo add helm --format helm
mer helm sync helm --upstream https://charts.jetstack.io -c cert-manager -c cert-manager@v1.15.3
```

- `--upstream` is the chart repository URL, the one you would give `helm repo add`.
- A chart without a version means its newest stable version. `name@version` is exactly that version; repeat a chart to keep several.
- Charts include their dependencies (`charts/` inside the archive), so nothing else needs mirroring.
- Each chart is checked against the SHA-256 digest in the upstream index. If a repository keeps its chart files on another host (GitHub releases, for example), allow it with `--allow-host github.com`; GitHub's asset download hosts are then allowed too.
- Charts published to OCI registries (`oci://...`) are not covered by this format.

### Container images

```text
mer repo add hub --format oci
mer oci sync hub -i library/alpine:3.20 -i library/nginx:1.27 --platform linux/amd64
```

- Use `name@sha256:...` to pin an image by digest.
- `--registry` selects another registry (default Docker Hub). Only images that can be pulled anonymously are supported.
- `--platform` is repeatable. Other platforms of a multi-platform image are not downloaded.

### Plain files

```text
mer repo add tools --format raw
mer repo sync-dir tools /path/to/directory
```

The repo becomes a copy of the directory tree.

### Contacting other hosts

The collector only connects to the upstream host you name, plus the hosts that upstream is known to use: `files.pythonhosted.org` for PyPI, `static.crates.io` for crates.io, `auth.docker.io` and its CDN hosts (`production.cloudfront.docker.com`, `production.cloudflare.docker.com`) for Docker Hub, `cdn01.quay.io` to `cdn03.quay.io` for quay.io, `pkg-containers.githubusercontent.com` for ghcr.io, and GitHub's release asset hosts whenever `github.com` is allowed. It honours `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY` when the collector reaches the internet through a proxy; the allowlist still applies to every destination. This includes redirects: a redirect to any other host is refused, never followed, and the error names the host. If that host is expected (a private registry's storage, a CDN), allow it with `--allow-host`. Redirects from https to http are always refused, and credentials are never sent on to another host.

## Run it from the web panel

Everything in the two sections above and below can also be done in the web panel's **Jobs** tab: create repositories, say what each mirrors (its *source*), sync, seal a bundle, write it to disk, and on the vault import it and retry repositories that wait.

Start the server with jobs enabled. The installer does this for you: the collector's panel listens on `127.0.0.1:8081`, and a vault installed with `--admin-listen` can import. A vault installed without `--admin-listen` runs no jobs, because its panel shares the address package clients use; its panel then shows the commands to run on the vault instead (`sudo mer import media`, `sudo mer import retry`).

```text
# collector
mer serve --listen 127.0.0.1:8081 --jobs --files /var/lib/mer/files \
    --bundle-key /var/lib/mer/keys/bundle.key --apt-gnupghome /var/lib/mer/keys/gnupg
# vault: packages for everyone, the panel on its own address
mer serve --listen 0.0.0.0:8443 --admin-listen 127.0.0.1:8444 --jobs --files /var/lib/mer/files --tls-cert ... --tls-key ...
```

- A job runs `mer` itself with the same options the command line takes, one job at a time. Its output is shown live and kept (the last 256 KiB). A job can be cancelled. Jobs that were running when the server stopped are marked *interrupted*.
- The source form for each format lists the same options as `mer <format> sync`; the server checks every value before saving it.
- Sealed bundles are listed, newest first, with the repositories each carries; "Write to disk" on one asks only for a new directory and a volume size. The Transfers page lists them too.
- On the vault, the Transfers page lists bundles that are partly received (how many segments have arrived, which are still missing), and "Retry waiting repositories" runs `mer import retry` for repositories that wait for room or an earlier bundle. Raising or removing a repository's size limit in its settings does the same by itself for a repository that waits for room.
- `--files` is the only directory panel users can name files in: lockfiles, `go.sum` files, local Maven repositories and keyrings for sources, the target of an export, the source of an import. Paths are relative to it and cannot lead outside, symbolic links included. Without `--files` those fields are refused.
- Who can do what: admins create repositories and edit sources; operators run syncs, seals, exports, imports and retries, and cancel jobs; viewers see everything. Every change and every job is in the audit log with the user's name.
- **Schedules** run syncs without anyone pressing a button: daily at a time on chosen days, or every so many hours. Each run queues a sync job for each chosen repository (or for every repository with a source), then, if asked, a seal, so the bundle carries what the syncs brought. A repository whose sync is still waiting or running is skipped rather than queued twice. Times are UTC. A run that came due while the server was down happens once when it is back. "Run now" runs a schedule straight away and keeps its next time. Operators manage schedules; scheduled jobs are in the audit log as `schedule <n>`. Writing a bundle to disk stays a step a person takes, since someone has to carry the disk.
- The installer also sets up `mer-sync.timer`, which runs `/etc/mer/sync.sh` once a day: the command-line way to say what to mirror. As installed, that script only seals. If you schedule from the panel instead, you can turn the timer off with `sudo systemctl disable --now mer-sync.timer`. Both can run side by side: a seal takes only snapshots that are complete, so it never picks up half of a sync that is still running.
- The newest 500 finished jobs are kept, with their logs; older ones are forgotten. The audit log keeps the record of every job.
- A source decides which hosts the collector contacts, so jobs are refused unless the panel is on a listener package clients cannot reach: `--admin-listen`, or `--listen` on loopback. From another machine, use an SSH tunnel: `ssh -L 8081:127.0.0.1:8081 collector`.

## Carry bundles across

### Seal

```text
mer export seal                   # the key: --key, else <data>/keys/bundle.key
```

This seals bundle N: everything that changed in any repo since bundle N-1. If nothing changed, it says so and creates nothing. Sealed bundles stay on the collector, so any of them can be exported again later.

### Removable media

```text
collector$ mer export media --seq 7 --out /media/bundle-7 --volume-size fat32
vault$     mer import media /media/bundle-7
```

- `--volume-size` is `fat32`, `dvd`, `bd25`, or a size such as `32G`. The bundle is split into volume files of at most that size.
- Volumes can be imported one medium at a time, in any order. After each one the vault prints which segments are still missing; the panel's Transfers page shows the same for every bundle not yet complete.
- A damaged volume costs only the segments it damaged. Import a second copy and only those are taken from it.
- The media is never written to.

### Data diode

On the vault, a receiver that keeps running:

```text
mer import diode --listen 0.0.0.0:9000 --link-key /data/keys/link.key
```

On the collector, for each bundle:

```text
mer export diode --seq 7 --to <vault address>:9000 --link-key /data/keys/link.key --rate-mbit 80 --passes 3
```

- `--rate-mbit` must not exceed what the diode carries. Anything above is lost without notice.
- Each pass sends new repair data, so more passes tolerate more loss. Two is a sensible minimum.
- The vault imports a bundle as soon as all its segments are complete. What the diode did not deliver can be completed from media, and the other way round: both transports feed the same bundle.
- A hardware diode does not answer ARP. Configure a static neighbour entry for the vault address on the sending host.

### When a bundle is lost

Bundles do not have to arrive in order. If bundle 7 never arrives and bundle 8 does, the repos that changed in 7 wait (state `incomplete`); all other repos move on. Export 7 again and import it, and the waiting repos catch up. Each bundle repeats the change lists of the previous 8, so only the content itself has to be re-sent.

## Review, approve, publish

Imported snapshots are sealed but not visible to clients. In the web panel, the Overview lists what is waiting; "Review changes" shows what publishing would add, update and remove, package by package and then file by file; then approve and publish. "Browse" on the Repositories page lists what a snapshot holds, as packages with their versions or as files, with search: the published snapshot (or the newest, while nothing is published), or any other one chosen in the dialog. From the command line:

```text
mer status                    # repos, snapshots, bundles
mer repo snapshots debian
mer approve debian 12
mer publish debian 12
mer rollback debian 11        # back to an older approved snapshot, immediately
mer reject debian 13          # a rejected snapshot can never be published
```

If you trust the collector fully and do not want a manual step, import with `--auto-publish`.

## Serve clients

The container image's `mer run` serves already (see [With the container image](#with-the-container-image)); the installer runs `mer serve` as a service. By hand:

```bash
mer serve --listen 0.0.0.0:8080 --admin-listen 0.0.0.0:8443 --public-url https://vault:8080 \
          --tls-cert /etc/mer/tls.crt --tls-key /etc/mer/tls.key --site-role vault
```

- `--listen` serves package clients. `--admin-listen` puts the web panel on a separate address so that client machines cannot reach it; without it the panel shares the first listener. `--no-admin` turns the panel off.
- `--public-url` is the address package clients use: scheme, host name and port, nothing else. The panel's "Client setup" writes it into every line it shows. Without it, the panel uses the address it was opened at when it shares the listener with the packages; on a listener of its own it guesses (its host name with the package port) and says so.
- `--tls-cert` and `--tls-key` are PEM files from your internal certificate authority. The key may be RSA (`RSA PRIVATE KEY`), PKCS#8 (`PRIVATE KEY`) or EC (`EC PRIVATE KEY`), not encrypted. Without them the server speaks plain HTTP, which also sends panel passwords in the clear.
- `--site-role collector` or `--site-role vault` (or `MER_ROLE`) says what this server is. The panel shows it in its title and top bar, also on the sign-in page, and words the Jobs and Transfers pages for it. Without it the panel guesses from the keys, trust file and bundles it finds. The installer sets it.
- The server stops cleanly on SIGTERM, SIGINT or SIGHUP (`docker stop`, `systemctl stop`, Ctrl-C): it stops accepting connections, gives requests in progress up to 3 seconds, and writes the download counters. A request still running after that may count a download that is not written.
- Imports and other `mer` commands can run next to the server on the same data directory (`docker exec mer mer import media ...`).
- Download counters and wishes (requests for what the vault does not have) are kept in memory and written every 5 seconds and when the server stops; a write that fails loses those seconds. The Wishlist and Traffic pages write them first; the Overview and the charts show what was last written.
- Clients choose what they ask for, so wishes are bounded: paths longer than 512 bytes are not wishes, one client address adds at most 100 new ones per 5 seconds, and the list holds 20,000 at most. When it is full, the oldest wishes asked for only once make room, then those not asked for in a day; those asked for more often and lately stay, and are always counted.

Client configuration, with `vault:8080` as the package listener:

| Client | Configuration |
|---|---|
| apt | `deb [signed-by=/etc/apt/keyrings/site.asc] https://vault:8080/debian bookworm main`, with the suites and components the repository holds. Get the key once from `https://vault:8080/debian/keys/site.asc` (`curl`, or `/usr/lib/apt/apt-helper download-file <url> <file>` where curl is missing) or by hand. |
| dnf, yum | A `.repo` file with `baseurl=https://vault:8080/rocky/`, `gpgcheck=1` and the distribution key. Install with `--disablerepo='*' --enablerepo=vault`, or disable the other repositories. |
| composer | `composer config -g repo.packagist composer https://vault:8443/php/` (with `composer config -g secure-http false` if the vault is on plain HTTP). |
| gem | `gem install --clear-sources --source https://vault:8443/gems/ <gem>`, or for good `gem sources --remove https://rubygems.org/ --add https://vault:8443/gems/` |
| bundle | `source "https://vault:8443/gems/"` in the Gemfile, or without changing Gemfiles `bundle config set --global mirror.https://rubygems.org https://vault:8443/gems/` |
| apk | `/etc/apk/repositories` with one line per Alpine repository mirrored, such as `https://vault:8080/alpine/main` and `.../community`, and nothing else. The keys the client has already check the index. |
| pip | `pip install --index-url https://vault:8080/pypi/simple/ <package>`, or `index-url` in `pip.conf`. |
| npm | `npm config set registry https://vault:8080/npm/`. Use `npm install --no-audit`: the vault has no audit service. |
| dotnet | `dotnet nuget add source https://vault:8080/nuget/v3/index.json --name vault`, and remove the default source. Restore works; searching for packages does not. |
| mvn | In `~/.m2/settings.xml`, a mirror `<mirrorOf>*</mirrorOf>` with `<url>https://vault:8080/maven/</url>`. Gradle: a `maven { url = uri("https://vault:8080/maven/") }` repository. |
| cargo | In `.cargo/config.toml`: `[source.crates-io]` `replace-with = "vault"` and `[source.vault]` `registry = "sparse+https://vault:8080/cargo/"`. Build works; `cargo search` and `cargo publish` do not. |
| go | `go env -w GOPROXY=https://vault:8080/go/ GOSUMDB=off GOTOOLCHAIN=local`. Downloads, `go mod tidy` and `go build` work; `go` still checks everything against the project's `go.sum`. |
| helm | `helm repo add vault https://vault:8080/helm/`, then `helm install` or `helm pull vault/<chart>` as usual. |
| docker | `docker pull vault:8080/hub/library/alpine:3.20`. The image name is `<vault>/<repo>/<upstream name>`. |
| files | `curl -O https://vault:8080/tools/<path>` |

On plain HTTP, clients need to be told to accept it: `--trusted-host vault` for pip, `--allow-insecure-connections` for the dotnet source, `insecure-registries` in Docker's `daemon.json`. apt, npm, cargo, go and helm accept `http://` URLs as they are (go then cannot send a token; see below).

The panel's "Client setup" button shows these lines for each repo with the `--public-url` address filled in, ready to paste: for apt the suites and components, and for apk the repositories, that the published snapshot holds (until something is published, it leaves them for you to fill in). For a private repo, paste a token into the dialog and it is written into the lines too (it stays in the page). Over HTTPS, the apt, apk and pip lines start with how to trust the server's certificate; with the one `mer run` made, they name its file (`/data/tls/cert.pem`), whose SHA-256 fingerprint the server printed when it made it. Copy the certificate from the server itself (by hand, or over `scp`) and compare its fingerprint (`openssl x509 -noout -fingerprint -sha256 -in cert.pem`); never fetch it with certificate checks turned off (`curl -k`), which would trust whoever answered. On a collector the lines say "this server": its packages are there to try, clients belong on the vault.

`/healthz` answers `ok` for load balancers and monitors (requests for it from the machine itself, as `mer healthcheck` makes, are not in the access log). `/metrics` exposes Prometheus metrics. Private repositories appear in `/metrics`, and in the list at `/` on a listener without the panel, only for a signed-in panel user or a token that reads them. Asking for one by name still tells that it exists (401 rather than 404): clients such as docker, mvn and dnf send their token only after a 401.

Requests the server cannot read (bad syntax, such as a raw backtick in the path, or headers over the limits below) are answered 400 or 431 before any handler sees them, so they are not in the access log; `mer_http_refused_requests_total` in `/metrics` counts them. Requests closed for being too slow are counted nowhere.

Everything served from a repository carries `Content-Security-Policy: sandbox allow-downloads`: a mirrored HTML page opened in a browser cannot run script as this server, where the panel and its sessions live, but its file links still download when clicked.

### Limits

The server is built to stay up under clients that misbehave, signed in or not:

| What | Limit |
|---|---|
| Request headers | 64 KiB and 100 lines, sent within 20 seconds (431 or the connection is closed) |
| Request body | 64 KiB for the panel's API, sent within 30 seconds. Nothing else takes a body, so elsewhere up to 1 MiB is read and dropped (the answer is what the path gives without one: 405 for a package file). A larger stated length gets 413 without being read |
| Idle connection | closed when no complete request arrives within 20 seconds, also between requests on a kept-alive connection; after 2 seconds when fewer than a tenth of the connection slots are free. A TLS handshake has 10 seconds, or 2 when slots are short |
| Stalled download | closed after 60 seconds in which the client read nothing; while fewer than a tenth of the slots are free, also when it took less than 16 KiB/s over 30 seconds |
| Connections | `--max-connections` per listener (default 1024), lowered to fit the open-file limit, which the server raises to its hard maximum first. More wait in the kernel's queue until one closes |
| Connections per client | `--max-connections-per-client` per listener and client address, an IPv6 /64 counting as one (default: a quarter of `--max-connections`). Beyond it, that client's own connection idle the longest is closed to make room, or, if none is idle, the new one is closed unanswered. Raise it for many clients behind one NAT address |
| Work at once | `--threads` requests worked on at once (default 16). Sending a file does not hold one, so slow downloads never block other clients |

**Behind a proxy.** Every client of a reverse proxy (or of a TLS proxy in front of `MER_PLAIN_HTTP`) reaches the server from the proxy's address. Name the proxy with `--trusted-proxies` (`MER_TRUSTED_PROXIES`; addresses or networks, comma-separated, such as `10.0.0.5` or `172.16.0.0/12`): requests from it are then taken to come from the last address in their `X-Forwarded-For` header that is not itself a trusted proxy, for the sign-in limits, the access log and the Traffic page, and the proxy is exempt from the per-client connection limit. Without it, one client's wrong passwords lock out every user behind the same proxy, and the proxy's connections count as one client's. nginx, HAProxy, Traefik and Caddy add the header (`proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;` in nginx). Never list an address that clients can connect from directly.

The same holds for a port Docker publishes on loopback, as `compose-vault.yml` does for the panel: Docker's port proxy connects from the bridge's gateway address, so every browser on that host is one client, and there is no header to tell them apart. Only people who can log in to the host reach that port; if one of them guesses passwords, the others wait for the lockout to pass (a minute per user name).

To check a build against the attacks these limits answer, run `scripts/attack.sh --binary <mer>`; it starts a throwaway server in Docker, attacks it and prints what it measured.

## Access control

### Panel users

```text
mer user add admin --role admin       # the first user must be an admin; prints a password once
mer user add olga --role operator
mer user list
mer user passwd olga                  # new generated password; ends her sessions (or "Set password" on the panel's Access page)
mer user disable olga
```

| Role | Can |
|---|---|
| viewer | See everything in the panel |
| operator | Also approve, reject, publish, roll back, import and retry (where jobs run) |
| admin | Also manage users (and set another local user's password), tokens and repository settings, and run garbage collection |

Add `--password-stdin` to supply a password instead of having one generated. Every sign-in and every change is in the audit log with the user's name. Sign-in is protected against guessing and floods:

- Five wrong passwords for one user name from one client address make that pair wait a minute. Others, including the real user at another address, can still sign in.
- Each client address may try 10 times at once, then once every 6 seconds (an IPv6 /64 counts as one address). A sign-in that works is not counted. Beyond that the answer is 429 before any password is checked.
- Names longer than 64 characters and passwords longer than 1024 are refused unchecked.
- Only a few passwords are checked at a time (up to 4, by CPU count), each in memory kept for the next one; a sign-in that waits more than 3 seconds for its turn gets 503.

### Sign in through a company directory (LDAP)

People can sign in to the panel with their directory account (OpenLDAP, Active Directory, FreeIPA). The panel finds the user with a search, checks the password by binding as that user, and reads the user's groups; the groups you name decide the role. Someone in none of them cannot sign in.

With the installer, fill in `/etc/mer/ldap.env` (it lists every setting, commented out) and restart the service (`sudo systemctl restart mer-vault`, or `mer-panel` on a collector). Upgrades never overwrite that file. By hand, the same settings are options of `mer serve`:

```text
mer serve ... \
  --ldap-url ldaps://dc1.example.org:636 \
  --ldap-ca-file /etc/mer/ldap-ca.pem \
  --ldap-bind-dn 'cn=mirror,ou=service,dc=example,dc=org' --ldap-bind-password-file /etc/mer/ldap-bind-password \
  --ldap-user-base 'ou=people,dc=example,dc=org' \
  --ldap-group-base 'ou=groups,dc=example,dc=org' \
  --ldap-admin-group mirror-admins --ldap-operator-group mirror-operators --ldap-viewer-group mirror-viewers
```

| Setting | Meaning |
|---|---|
| `--ldap-url` | `ldaps://host:636`, or `ldap://host:389` with `--ldap-starttls` so nothing is sent unencrypted |
| `--ldap-ca-file` | The CA that signed the directory's certificate. Only it is trusted for the directory; without it, the system's CAs are |
| `--ldap-bind-dn`, `--ldap-bind-password-file` | The account that looks users up. The password is read from a file, never from the command line. Without them, the search is anonymous |
| `--ldap-user-base`, `--ldap-user-filter` | Where users are and how one is found. The filter defaults to `(uid={user})`; for Active Directory use `(sAMAccountName={user})` |
| `--ldap-group-base`, `--ldap-group-filter` | Where groups are. Without a base, the user's `memberOf` attribute is read instead |
| `--ldap-admin-group`, `--ldap-operator-group`, `--ldap-viewer-group` | Groups, by name (`cn`) or full DN, that grant each role. Repeatable on the command line; one each in the settings file |

- Local users (such as `admin` from the installer) are checked first, and still work when the directory is down or not answering. A directory user who cannot be checked gets "the directory cannot be asked right now"; the reason is in the audit log.
- The role is read from the directory at every sign-in, so moving someone between groups takes effect the next time they sign in. Changing a directory user's role in the panel lasts only until then.
- A directory user has no password here and cannot be given one. An administrator can still disable a directory user in the panel, which shuts them out whatever the directory says.
- Nothing a user types can change the search: names are escaped, names that could not be local user names are not sent at all, and an empty password is refused before anything reaches the directory.
- Each step waits at most 10 seconds for the directory.

### Private repositories

By default a published repo can be read by any machine that reaches the vault. To require a token:

```text
mer repo private debian on
mer token add build-farm --repo debian     # prints the secret once
mer token list
mer token revoke build-farm                # takes effect immediately
```

A token without `--repo` is valid for every repo. Clients send the token as a password:

| Client | Where the token goes |
|---|---|
| apt | `/etc/apt/auth.conf.d/vault.conf` (mode 600): `machine https://vault:8080/debian/ login any password <token>`. The site key too needs it: `curl -u any:<token> -o /etc/apt/keyrings/site.asc https://vault:8080/debian/keys/site.asc` |
| dnf, yum | `username=any` and `password=<token>` in the `.repo` file |
| apk | In the repository line: `https://any:<token>@vault:8080/alpine/main` |
| bundle | `bundle config set --global https://vault:8443/gems/ any:<token>` |
| composer | `composer config -g http-basic.vault:8443 any <token>` (the host name with the port, unless it is 80 or 443) |
| gem | The token in the source URL: `--source https://any:<token>@vault:8443/gems/` |
| pip | `index-url = https://token:<token>@vault:8080/pypi/simple/` |
| npm | `.npmrc`: `//vault:8080/npm/:_authToken=<token>` |
| dotnet | `dotnet nuget add source ... --username any --password <token> --store-password-in-clear-text` |
| mvn | A `<server>` with the mirror's `<id>`, any `<username>` and the token as `<password>` in `settings.xml` |
| cargo | In `.cargo/config.toml`, define the vault as `[registries.vault]` `index = "sparse+https://vault:8080/cargo/"` (instead of `[source.vault]`), keep `replace-with = "vault"`, and add `[registry]` `global-credential-providers = ["cargo:token"]`. Put the token in `~/.cargo/credentials.toml` as `[registries.vault]` `token = "<token>"`, or in `CARGO_REGISTRIES_VAULT_TOKEN`. `cargo login` does not work, because the vault has no registry API. |
| go | `~/.netrc`: `machine vault:8080 login go password <token>` (the machine name includes the port). Go sends credentials only over HTTPS, so a private Go repo needs the vault on TLS. |
| helm | `helm repo add vault https://vault:8080/helm/ --username any --password <token>` |
| docker | `docker login vault:8080` with any user name and the token as password |

The apt, Cargo, Go and Helm flows are tested end to end with real clients, as are open Maven and RPM repositories. The others rely on the same Basic and Bearer handling, which is covered by the server's tests. Cargo sends the token on its own, without `Bearer`, which the vault also accepts.

## Day-to-day operation

```text
mer status                       # one-screen summary of both transfer and repo state
mer wishlist                     # what clients asked for and did not get
mer audit                        # recent audit entries, and a check of the whole chain
mer fsck --deep                  # re-hash every stored file against its digest
```

**Wishlist.** Requests for packages, projects or images that are not mirrored are counted. Use the list to decide what to add to the next sync: the panel's Wishlist page shows, for each item, what to add on the collector (for example `--requirement=django`), in the same words as the repository's source in the Jobs tab and the sync command. "Download as text" gives the whole list as a file to carry across. `mer wishlist` reads what the server has written, so a request shows up there up to 5 seconds after it was made. (apt clients do not ask the server for packages missing from the index, so apt wishes do not appear.)

**Dashboards.** The Overview and Traffic pages chart downloads, data sent, requests for missing items and storage over 24 hours, 7 days, 30 days or a year. The values are kept per hour in the database.

**Freshness.** Each repository shows how old its published content is. Give it a limit, and it is reported as out of date once what is published is older:

```text
mer repo stale debian 14         # report debian when its content is more than 14 days old
mer repo stale debian off
```

The same setting is under "Settings" on the Repositories page.

**Space.** Content stays as long as a retained snapshot refers to it.

```text
mer repo quota debian 200G       # refuse snapshots that would exceed this (0 removes the limit)
mer compact debian 12            # forget snapshots older than 12; they can no longer be rolled back to
mer gc --grace-hours 24          # delete content nothing refers to any more
```

Garbage collection only removes content that has been unreferenced for the grace period. Keep the default unless you are sure no import or sync is running. In the panel, admins find it under "Maintenance" on the Overview ("Free space…"), always with the 24-hour grace; where the server runs jobs it is a job, queued after the jobs before it.

**Backups.** Everything is in the data directory. Stop the container, copy the volume, start it again. The collector's keys (`/data/keys`) are small; also back them up separately and keep them offline. A collector whose bundle key is lost needs every vault to trust a new one.

**Upgrades.** Pull the new image and start a new container on the same volumes. The database is upgraded in place on first start. Upgrade the vault before the collector if a release changes the bundle format; the changelog says when that is the case. Back up first.

From release 1.4.0's image, where containers ran `mer serve` or `sleep infinity` with `--entrypoint` and kept keys in a `/keys` volume:

- Run `mer run` (the default command) with `MER_ROLE`, and keep mounting the `/keys` volume: the collector then uses `/keys/bundle.key` and `/keys/gnupg` as they are, so vaults and apt clients keep trusting it. Or copy both into `/data/keys` once, or name them with `MER_BUNDLE_KEY` and `MER_APT_GNUPGHOME`. It never makes a new key while bundles sealed with the old one exist.
- A container that still runs something else with `--entrypoint` (such as `sleep infinity` for `docker exec`, or `mer import diode`) needs `--no-healthcheck`: the image's health check looks for the listeners of `mer run` and would mark it unhealthy.
- Keep `MER_ROLE` right: a vault's data started as a collector, or the other way round, is refused.
- Clients move. 1.4.0's guide ran `mer serve` with packages on 8080 (HTTPS with your certificate from `/keys`, else plain HTTP) and the panel on 8443 with `--admin-listen`, else on 8080 too; `mer run` serves packages over HTTPS on 8443 and the panel on 9443, with a self-signed certificate it makes in `/data/tls` on the first start. Point every client at `https://<host>:8443/<repo>/` and give it `/data/tls/cert.pem` to trust (the panel's "Client setup" shows how for each format). To keep the old addresses instead, set `MER_LISTEN=0.0.0.0:8080` and `MER_PANEL_LISTEN=0.0.0.0:8443`, and either `MER_TLS_CERT` and `MER_TLS_KEY` naming your certificate or `MER_PLAIN_HTTP=true`; plain HTTP covers the panel too, so then keep it to a trusted network or put a TLS proxy in front.
- If a first start stopped because a key was missing, nothing was made: mount the old keys and start again. A start that finds two different keys of one name, in `/data/keys` and in `/keys`, stops and says which; name the one vaults and apt clients trust with `MER_BUNDLE_KEY` or `MER_APT_GNUPGHOME`, or move the other away.

## Troubleshooting

| What you see | What it means | What to do |
|---|---|---|
| Container `unhealthy` | `mer healthcheck` got no `200` from `/healthz` on a listener `mer run` wrote to `/data/listeners` | `docker logs`; `docker exec <container> mer healthcheck` says which listener. A container that does not run `mer run` (its `--entrypoint` was changed) needs `--no-healthcheck` |
| `this data directory belongs to a vault` (or a collector) at start | `MER_ROLE` names the other role than the data was made for | Fix `MER_ROLE`; to change the role on purpose, write it into `/data/role` |
| `the bundle signing key ... is missing, but this collector has sealed bundles` | The key used so far is not where the collector looks, often after moving from a `/keys` volume | Mount the old key, or name it with `MER_BUNDLE_KEY`; only if it is lost for good, set `MER_NEW_KEYS=true` and trust the new public key on every vault |
| A client is refused or cut off at once, and the log says `refusing connections from` | That address holds `--max-connections-per-client` connections already | Name a proxy in front with `--trusted-proxies`, or raise the limit for a NAT address |
| Lost the setup token | It is printed at each start while no user exists | `docker restart` and read the new one from `docker logs`, or set `MER_ADMIN_PASSWORD_FILE` |
| Repo state `incomplete` | Its changes arrived but some content did not (an earlier bundle is missing) | Re-export and import the bundle named in the detail |
| Repo state `waiting_base` | The vault is more than 8 bundles behind for this repo | Import the missing bundles, oldest first |
| Repo state `quota_blocked` | The snapshot would exceed the repo's quota | Raise the quota or compact, then `mer import retry` (in a panel that runs jobs, raising the limit retries by itself; otherwise "Retry" on the Transfers page shows the command) |
| Repo state `diverged` | The vault's history for this repo differs from the collector's | Do not force it. Check whether the repo was changed on the vault, or whether two collectors use one channel |
| `a different bundle is already recorded for seq N` | Two different signed bundles claim the same number | Stop. One collector data directory was restored from an old backup or duplicated |
| `signature check failed` on import | The bundle was not signed by a key in the trust file | Check `trust.txt` against the collector's `mer key pub /data/keys/bundle.key` (the key it prints at each start) |
| apt: `NO_PUBKEY` | The client does not have the site key | Install `keys/site.asc` and reference it with `signed-by=` |
| `401` from a client | The repo is private and the token is missing, wrong or revoked | See [Private repositories](#private-repositories) |
| docker: `server gave HTTP response to HTTPS client` | Docker expects TLS | Serve with TLS, or list the vault under `insecure-registries` |
| dotnet: `NU1302` | NuGet refuses plain HTTP sources | Serve with TLS, or add `allowInsecureConnections="true"` to the source |
| go: `refusing to pass credentials to insecure URL` | Go does not send tokens over plain HTTP | Serve with TLS and put the token in `~/.netrc` |
| go: an error naming `sum.golang.org` | The client tries to reach the checksum database | `go env -w GOSUMDB=off`; the collector already checked every hash against it |
| go: an error about a newer Go toolchain | A module asks for a newer Go than the client has, and go tries to download one | `go env -w GOTOOLCHAIN=local`, and use an older version of that module or a newer Go |
| dnf: `GPG check FAILED` or `public key ... is not installed` | The client does not have the distribution key | Point `gpgkey=` at the distribution's key file, which the distribution's own images ship in `/etc/pki/rpm-gpg/` |
| `repomd.xml does not verify` on the collector | The keyring is not the key that signed the repository | Use the distribution's key for that release (for example `RPM-GPG-KEY-Rocky-9`) |
| apk: `UNTRUSTED signature` on a client | The client does not have the key that signed the index | Use an Alpine image of the same release, or install `alpine-keys` |
| `not signed by a trusted key` on the collector | `--keys` does not hold the key that signed the index | Copy `/etc/apk/keys` from an Alpine machine of that release |
| apk: `ERROR: <package>: HTTP 404` | The package is not mirrored | It is on the wishlist; add it to the sync with `-p` |
| composer: `Failed to download ... from dist: ... api.github.com` | The lock file was made upstream and names GitHub's archives | Run `composer update` against the vault instead of `composer install`; it keeps the locked versions and points the lock at the vault |
| composer: `Filter list data could not be fetched ... repo.packagist.org` | Composer looks for packagist's malware filter list | Harmless; Composer ignores the failure |
| bundle: `Could not find gem 'x' in rubygems repository` | The gem, or a version that fits, is not mirrored | It is on the wishlist; add it with `-g`, or sync the project's `Gemfile.lock` with `--lockfile` |
| bundle: a gem needs a native build that fails | The precompiled build for that platform is not mirrored | Add the platform with `--platform` (as `bundle platform` names it) |
| mvn: `Could not resolve dependencies` or `Plugin ... could not be resolved` | The artifact or plugin is not mirrored | It is on the wishlist; build the project once on a connected machine and sync with `--from-m2` |
| pip: `is not a trusted or secure host` | pip refuses plain HTTP indexes | Serve with TLS, or pass `--trusted-host` |
| Sync warns `depends on X, which upstream does not provide` | A dependency could not be satisfied in that upstream | Usually harmless for optional items; otherwise add the upstream or component that has it |
| The panel says no user exists yet | A fresh vault has no accounts | `mer user add admin --role admin` on the vault host |
