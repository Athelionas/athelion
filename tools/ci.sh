#!/bin/bash
# The checks of a commit, in a fresh Arch Linux container, as root: what
# .github/workflows/ci.yml runs, and what tests it locally.
#
#     podman run --rm -v "$PWD":/work:O docker.io/library/archlinux:base-devel /work/tools/ci.sh
#
# (`:O` keeps the container's build out of the checkout.) It installs the
# build tools from the distribution and the pinned Rust toolchain with
# rustup, then builds the web UI and checks its types, checks the
# formatting, runs clippy, builds the documentation of the library and the
# release with the web UI, and runs the tests: those of the workspace, and
# those of the web UI, its screens in a headless Chromium against the
# daemon just built. No test may be skipped.
set -euo pipefail
[[ $# -eq 0 ]] || { sed -n '2,13s/^# \{0,1\}//p' "$0" >&2; exit 2; }
cd "$(dirname "$(dirname "$(realpath "$0")")")"

pacman -Syu --noconfirm --needed base-devel git rustup nodejs pnpm chromium
rustup toolchain install        # the one of rust-toolchain.toml

step() { printf '\n>> %s\n' "$*"; }

step "web UI: dependencies, types, build"
(cd web && pnpm install --frozen-lockfile && pnpm run check && pnpm build)
step "formatting"
cargo fmt --all --check
step "clippy"
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
step "documentation of the library"
RUSTDOCFLAGS="-D warnings" cargo doc --locked -p athelion-core --no-deps
step "release build"
cargo build --locked --release -p athelion-cli -p athelion-daemon --features athelion-daemon/webui
step "tests"
cargo test --locked --workspace --features athelion-daemon/webui
step "tests of the web UI"
ATHELION_DAEMON=$PWD/target/release/athelion-daemon pnpm --dir web test | tee web-test.log
# (The reporter marks its summary with `#` or with `ℹ`, by Node's version.)
if ! grep -q -E '^(#|ℹ) skipped 0$' web-test.log || ! grep -q -E '^(#|ℹ) fail 0$' web-test.log; then
    echo "tests of the web UI failed or were skipped" >&2
    exit 1
fi
rm web-test.log
