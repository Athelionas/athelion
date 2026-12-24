<p align="center"><img src="assets/logo.svg" width="128" alt="Athelion"></p>

# Athelion: a BitTorrent client for servers

A BitTorrent client written from scratch in Rust, the protocol engine
included, for a machine that is always on: a daemon with an HTTP API, a web
UI embedded in it, and a command-line tool.

- **The whole protocol in one library.** Torrent files and magnet links;
  BitTorrent v1, v2 and hybrid torrents; trackers over HTTP(S) and UDP, the
  DHT over IPv4 and IPv6, peer exchange and local discovery; web seeds;
  uTP beside TCP; obfuscated connections; port mapping with NAT-PMP and
  UPnP. `crates/athelion-core` can be built upon by other programs.
- **Managed from a browser.** Files, their priorities and names, labels and tags,
  limits for everything, for a label, a torrent or a peer, schedules, the
  queue, peers and trackers, charts of the rates, the settings and the log.
- **Or from a terminal and scripts.** `athelion remote` and the API under
  `/api/v1`, with revocable tokens.
- **No privileges.** Runs as an unprivileged user in a strict systemd
  sandbox (`packaging/systemd/athelion.service`); what the daemon may write
  to and run is set in its configuration file only, never through the API.
- **Closed by default.** The API listens on loopback, and addresses on
  private networks that torrents, trackers and peers name are not called.

![The Athelion web UI](assets/screenshot.png)

## Status

Version 0.12.0: the version is below 1.0, and
[CHANGELOG.md](CHANGELOG.md) says what each release changes. The tests of
the workspace and of the web UI pass on Linux 7.3, and transfers were tried
in both directions against libtorrent, an independent implementation.
Peers in browsers (WebTorrent: WebRTC peers that WebSocket trackers
introduce) are met where `[peers] webrtc` is switched on; it is off by
default. Not supported: proxies, RSS feeds and search plug-ins.

## Requirements

- Linux on x86-64 (the releases), or 64-bit ARM when built from source;
  glibc.
- Rust to build; the releases are built and tested with 1.100, which
  `rust-toolchain.toml` pins for rustup. Node.js and pnpm to build the web
  UI, at build time only.
- For the best connectivity, a port that peers can reach from outside
  (TCP and UDP); see [packaging/README.md](packaging/README.md).

## Layout

| Path | Purpose |
|---|---|
| `crates/athelion-core` | Protocol engine (library) |
| `crates/athelion-cli` | `athelion` command-line tool |
| `crates/athelion-daemon` | `athelion-daemon`: persistent daemon with an HTTP API |
| `web` | Web UI (Svelte), embedded into the daemon at build time |

## Building

```sh
cargo build --release
cargo test --workspace
```

The web UI is optional. To include it, build it first (this needs Node.js and pnpm at
build time only) and enable the `webui` feature:

```sh
(cd web && pnpm install --frozen-lockfile && pnpm build)
cargo build --release -p athelion-daemon --features webui
```

The daemon then serves the UI at the root of its API address. For UI
development, run `pnpm dev` in `web/`; it proxies `/api` to a daemon on
`127.0.0.1:8080`.

## Running the daemon

Create a configuration file (default path `/etc/athelion/config.toml`):

```toml
state_dir = "/var/lib/athelion"
download_dir = "/srv/torrents"

[api]
listen = "127.0.0.1:8080"   # plain HTTP unless a certificate is configured
#tls_certificate = "/etc/athelion/tls/fullchain.pem"   # serve HTTPS directly
#tls_key = "/etc/athelion/tls/privkey.pem"
secure_cookies = false      # set to true behind an HTTPS reverse proxy

[peers]
listen = "0.0.0.0:6881"

[trackers]
allow_private_addresses = false   # also applies to peers from trackers, PEX and the DHT
failing = "promote"               # a tracker that keeps failing moves a tier later, and back; "demote", "off"

[dht]
enabled = true              # needed for magnet links without trackers
```

The DHT makes the host's address visible to other DHT nodes and contacts
third-party bootstrap nodes on the first start; see
`packaging/config.toml` for the full set of options.

Set the API password (at least 12 characters), then start the daemon:

```sh
athelion-daemon --config /etc/athelion/config.toml set-password
athelion-daemon --config /etc/athelion/config.toml
```

Transfer limits, the choice and priority of files, the list of connected
peers, tracker status and editing, and a re-check of the data are available
in the web UI and through the API (`/settings`, and under `/torrents/{id}`:
`/files`, `/peers`, `/trackers`, `/announce`, `/recheck`).

Peer connections are obfuscated where the other side supports it
(`[peers] encryption`; with `"handshake"` only the handshake is, and the
data costs no cipher where the peer agrees), and peers that keep sending corrupt data are banned
for an hour. Scripts can use the API with a revocable token created in the
web UI's settings:

```sh
curl -H "Authorization: Bearer ath_…" http://127.0.0.1:8080/api/v1/torrents
```

Torrents are saved to `download_dir`, or to a directory chosen when adding
them that lies below it or below one of the `allowed_dirs`; their data can
be moved between these places later.

The API is served under `/api/v1`.

## Controlling the daemon from a terminal

The `athelion` command can manage a running daemon with an API token made
in the web UI (Settings, API tokens). The token is read from a file or
from the environment, never from the command line:

```sh
export ATHELION_URL=https://torrents.example.org   # default: http://127.0.0.1:8080
export ATHELION_TOKEN_FILE=~/.config/athelion/token   # mode 600
athelion remote status
athelion remote list            # or: list --json, for scripts
athelion remote add ./example.torrent /srv/torrents/isos
athelion remote add --paused ./example.torrent   # started later with resume
athelion remote pause 3f2a      # the beginning of an identifier is enough
athelion remote show 3f2a       # also: files, peers, trackers
athelion remote skip 3f2a 0,3-5 # file numbers as `files` lists them; `want` selects
athelion remote limit 3f2a 500 0  # KiB per second down and up; 0 is unlimited
athelion remote limits 2048 512   # the same for all torrents together
athelion remote remove 3f2a --delete-data
athelion remote web-seeds 3f2a  # also: locations, where torrents may be saved
athelion remote disconnect 3f2a 192.0.2.7:6881   # a peer, as `peers` lists it
```

Plain HTTP is accepted for this host only. `ATHELION_CA_FILE` names a
certificate to trust when the daemon's is not publicly trusted.

## Installing

The releases page of the repository offers an Arch Linux package, and for
other x86-64 distributions with glibc an archive of the programs with the
unit, the settings file and the installation notes:

```sh
gh attestation verify athelion-0.12.0-1-x86_64.pkg.tar.zst --repo Athelionas/athelion
pacman -U athelion-0.12.0-1-x86_64.pkg.tar.zst
```

These files are built from the tag by the repository's release workflow
(`.github/workflows/release.yml`) and signed with a GitHub artifact
attestation: a Sigstore signature that names the commit and the workflow
run that produced the file, made with an identity that exists only for that
run, so there is no signing key that could be lost or stolen. `gh
attestation verify` (GitHub CLI) checks it; `SHA256SUMS` alone detects a
damaged download, not a replaced file. The signature says where a file was
built, not that it is fit for a purpose: a downloaded binary remains a
third-party component, and it rests on GitHub's build service and the
public Sigstore service. Where that does not suffice, build from the
source: `packaging/ci.sh` builds the files of a release again from its
tag, in a container, and since version 0.6.1 the result is meant to be
the same byte for byte as what was published, as long as the build tools
of the distribution are the same, so that `sha256sum` can compare the
two.

`packaging/arch` builds a package from the commit that is checked out
(uncommitted changes are not packaged):

```sh
cd packaging/arch
makepkg --syncdeps --clean       # runs the tests
pacman -U athelion-*.pkg.tar.zst
```

A release is built from its tag, with the release's own version number:

```sh
git clone --branch v0.12.0 https://github.com/Athelionas/athelion.git
cd athelion
packaging/aur.sh https://github.com/Athelionas/athelion.git
cd packaging/aur
makepkg --syncdeps --clean
pacman -U athelion-*.pkg.tar.zst
```

The package installs `/usr/bin/athelion` and `/usr/bin/athelion-daemon`,
`athelion.service`, a dedicated system user, the settings file
`/etc/athelion/config.toml` and the documentation under
`/usr/share/doc/athelion`. As installed, no password is set and the service
is not enabled. See [packaging/README.md](packaging/README.md) for the
first start, remote access, the firewall and file locations.

* The build uses the distribution's `rust` package, or rustup with the
  toolchain pinned in `rust-toolchain.toml`. It downloads the crates of
  `Cargo.lock` and the packages of `web/pnpm-lock.yaml` while preparing,
  and then builds and tests without network access.
* The binaries contain no path of the build host. The package's
  `.BUILDINFO` records the build directory and the packager as makepkg
  always does; set `BUILDDIR` and `PACKAGER` in `makepkg.conf` if that
  matters.
* An upgrade does not touch a running daemon; restart the service to run
  the new version. `/etc/athelion/config.toml` is kept.
* The package is not signed. Install it only from a build you made or whose
  origin you can verify.

## Security and privacy

- **Sign-in.** One account. The password is stored as an Argon2id hash;
  repeated failures are slowed down per address. A session ends after an
  hour without use and after a day at most, or after 30 and 90 days when
  it was asked to be kept. API tokens are stored as hashes and can be
  revoked one by one.
- **Transport.** Without a certificate the API speaks plain HTTP and
  listens on loopback only; it serves HTTPS with a certificate of its own
  (TLS 1.2 and 1.3) or behind a reverse proxy. Do not expose the plain
  port beyond the host.
- **What the API cannot change.** Directories the daemon may write to, the
  addresses it listens on, TLS, the proxies it trusts and the program run
  on completion are set in the configuration file only: a session or a
  token does not widen the daemon's reach on the file system or the
  network.
- **No calls into the own network.** Trackers, web seeds, the torrent file
  a magnet link names and peers on private, loopback and link-local
  addresses are refused unless the configuration allows them, so that a
  torrent cannot make the host call services on its own network.
- **Names from outside are never paths.** File names of a torrent are
  checked when it is read and resolved below the download directory,
  without following symbolic links out of it.
- **Least privilege.** The systemd unit runs the daemon as its own user
  with no capabilities, a read-only file system but its state directory,
  a system call filter and no access to devices or home directories.
- **Personal data.** The addresses of peers are personal data under the
  GDPR. They are held in memory while a torrent runs and shown to whoever
  is signed in; addresses banned by hand and the last lines of the log
  (in memory only) are the only ones kept beyond that. The journal of the
  host receives what the daemon logs.
- **What others see.** BitTorrent is not anonymous: trackers, DHT nodes
  and peers see the host's address and which torrents it takes part in.
  The DHT contacts third-party bootstrap nodes on its first start.
  Obfuscation hides the protocol from a casual observer, not the address.
- The operator remains responsible for the network controls around the
  host (ISO/IEC 27001 A.8.20–A.8.22) and for what is downloaded and shared
  under the rules that apply to them.

## Testing

```sh
cargo test --workspace           # the library, the daemon and the command-line tool
pnpm --dir web test              # the web UI: its logic, and its screens in a headless Chromium
podman run --rm --cap-add NET_ADMIN -v "$PWD":/work:O docker.io/library/archlinux:base-devel /work/tools/ci.sh
harness/run.sh units             # the systemd unit, in a virtual machine (needs KVM, QEMU and podman)
tools/coverage.sh                # line coverage of the tests (needs the llvm-tools component)
```

The tests of the library run whole transfers between sessions on loopback:
downloads and seeding over TCP and uTP, magnet links, the DHT, trackers,
web seeds, both versions of the format, and what peers do wrong. Those of
the daemon drive it through its API. The screens of the web UI are tested
in a headless Chromium against a daemon built with the UI
(`ATHELION_DAEMON` names it); they are skipped where there is no Chromium.
No test needs privileges or a network beyond loopback.

`harness/run.sh units` boots a virtual machine without a network device
and tests the unit as the package installs it, under systemd and inside
its sandbox: the daemon runs as its own user without capabilities, its
API is guarded and not reachable from outside, it takes a torrent from a
peer in a network namespace and gives it back, refuses a directory that
is not allowed, takes a new password while it runs, keeps its torrents
over a restart, and logs no complaint.

Every commit on `main` is checked by `.github/workflows/ci.yml`: the web
UI's types and build, formatting, clippy, the documentation of the library,
the release build, every test and their line coverage, in a fresh Arch
Linux container (`tools/ci.sh`, which runs the same locally, as above),
and then the unit in the virtual machine, with the programs of that
build.

## Third-party components

Any of these, the container images and a downloaded release are
third-party components that users in regulated environments must review
before use. The crates' versions are fixed by `Cargo.lock`, those of the
web UI's packages by `web/pnpm-lock.yaml`.

| Component | Purpose |
|---|---|
| tokio | Asynchronous runtime |
| axum (with hyper) | HTTP server of the API |
| reqwest, rustls, tokio-rustls, ring | HTTP(S) to trackers and web seeds; HTTPS of the API |
| sha1, sha2, num-bigint, rand | Piece hashes, the key exchange of obfuscated connections, random numbers |
| argon2 | Password hashing |
| redb | The daemon's database |
| serde, serde_json, toml | Configuration and API data |
| rustix, socket2 | File operations below a directory, socket options |
| jiff | The time of day for schedules |
| rust-embed | Embeds the web UI in the daemon |
| rpassword, thiserror, tracing, tracing-subscriber | Password prompt, errors, logging |
| Svelte, Vite, TypeScript, svelte-check | The web UI and its build (build time only) |
| Fraunces, Instrument Sans, Martian Mono | Typefaces bundled in the web UI |
| `docker.io/library/archlinux`, Chromium | CI and release builds: the container image, and the browser of the web UI's tests |
| GitHub Actions (`checkout`, `upload-artifact`, `download-artifact`, `attest-build-provenance`), Sigstore | CI and release workflow only, pinned to commits |

At run time the daemon uses no service of its own choosing but the DHT's
bootstrap nodes named in its configuration; everything else it contacts is
named by the torrents it is given.

The typefaces are each under the SIL Open Font License 1.1.

## Licence

Athelion is free software: you can redistribute it and/or modify it under
the terms of the GNU General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option)
any later version (`LICENSE`). It is distributed in the hope that it will
be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.
