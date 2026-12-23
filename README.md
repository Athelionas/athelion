<p align="center"><img src="assets/logo.svg" width="96" alt="Athelion logo"></p>

# Athelion

Athelion is a BitTorrent client for servers, written in pure Rust, including
the protocol engine, with an optional web UI. It downloads and seeds from
`.torrent` files and magnet links, and finds peers through trackers, the DHT
and peer exchange. It is under active development: the version is below
1.0, and [CHANGELOG.md](CHANGELOG.md) says what each release changes.

![The Athelion web UI](assets/screenshot.png)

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
(`[peers] encryption`), and peers that keep sending corrupt data are banned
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

Each release on the repository's releases page has an Arch Linux package
and an archive of the programs for other x86-64 distributions with glibc,
with their checksums. They are built from the release's tag by the
repository's release workflow and carry a signed attestation of that:

```sh
gh attestation verify athelion-0.1.0-1-x86_64.pkg.tar.zst --repo <owner>/<repository>
sudo pacman -U athelion-0.1.0-1-x86_64.pkg.tar.zst
```

To build the package from a checkout instead (the commit that is checked
out; uncommitted changes are not packaged):

```sh
cd packaging/arch && makepkg --syncdeps --clean
```

The package installs the binaries, a hardened systemd unit and a dedicated
system user. See [packaging/README.md](packaging/README.md) for the first
start, remote access and file locations.

## Development

```sh
podman run --rm -v "$PWD":/work:O docker.io/library/archlinux:base-devel /work/tools/ci.sh
```

runs what the repository's CI checks, in a fresh container: the web UI's
types and build, formatting, clippy, the release build and every test.

## Credits

The web UI bundles the Fraunces, Instrument Sans and Martian Mono typefaces,
each under the SIL Open Font License 1.1.

## Licence

Athelion is licensed under the GNU General Public License, version 3 or (at
your option) any later version (`GPL-3.0-or-later`). See [LICENSE](LICENSE).
