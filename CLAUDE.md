# CLAUDE.md

Athelion: a BitTorrent client for servers in pure Rust, with a daemon, an
HTTP API, an embedded web UI and a command-line tool. `README.md` and
`packaging/README.md` document it for operators; this file covers what is
needed to change the code safely.

## Layout

| Path | Contents |
|---|---|
| `crates/athelion-core` | The protocol engine, a library: metainfo, storage, peers, trackers, DHT, uTP, obfuscation, port mapping, WebRTC peers (feature `webrtc`). |
| `crates/athelion-cli` | `athelion`: downloads and creates torrents by itself; `athelion remote` talks to a daemon. |
| `crates/athelion-daemon` | `athelion-daemon`: configuration, database, accounts and tokens, the API under `/api/v1`, the embedded web UI (feature `webui`). |
| `web/` | The web UI (Svelte 5, Vite, TypeScript, pnpm). |
| `tools/ci.sh` | The checks of `.github/workflows/ci.yml`, in a fresh container; `tools/coverage.sh`: line coverage of the tests. |
| `harness/` | `run.sh units`: the systemd unit as installed, sandbox included, in a KVM virtual machine built with podman. |
| `packaging/` | `arch/PKGBUILD` builds the checked-out commit; `aur.sh` derives the definition of a published release from it; `binaries.sh` builds a release's downloadable files; `ci.sh` does so in a fresh container for `.github/workflows/release.yml`, which signs and publishes them when a tag is pushed. `systemd/`, `config.toml`: what the package installs. |

## Commands

```sh
cargo build --workspace --all-targets
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings   # needs web/dist
RUSTDOCFLAGS="-D warnings" cargo doc -p athelion-core --no-deps
cargo fmt --all                               # rustfmt.toml: max_width 160
(cd web && pnpm install --frozen-lockfile && pnpm run check && pnpm build)
cargo build --release -p athelion-daemon --features webui   # after every `pnpm build`
ATHELION_DAEMON=$PWD/target/release/athelion-daemon pnpm --dir web test   # needs Chromium
podman run --rm --cap-add NET_ADMIN -v "$PWD":/work:O docker.io/library/archlinux:base-devel /work/tools/ci.sh   # what CI checks
harness/run.sh units                          # the unit in a virtual machine (after the release build)
(cd packaging/arch && makepkg -d -f)          # the package, from the last commit (commit first)
```

- The toolchain is pinned (`rust-toolchain.toml`). Use pnpm, not npm.
- A package build must never install or update a toolchain, and its build
  and check steps run offline. Paths of the build host are kept out of the
  binaries by `--remap-path-prefix` in the `PKGBUILD`.
- Tests need no privileges and no network beyond loopback; CI runs them as
  root in a container.

## Invariants

- `unsafe` is forbidden in the workspace.
- What decides where the daemon may write and what it may run (directories,
  listening addresses, TLS, trusted proxies, `on_complete`) is set in the
  configuration file only, never through the API.
- Addresses that torrents, trackers and peers name are held to the address
  policy (`tracker::Policy`): nothing makes the host call its own network
  unless the configuration allows it.
- Examples, tests and documentation use documentation addresses and
  placeholder names only. Nothing in the repository names a person, a
  host, a network or a tracker of a real deployment.
- `LIMITATIONS.md` is the maintainer's working file. It is ignored by git
  and is not published; do not link to it or quote it.

## Releases

See `.claude/skills/release/SKILL.md`. Tags and `main` cannot be rewritten
on the hosting side: check before pushing.
