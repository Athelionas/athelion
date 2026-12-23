#!/bin/bash
# The checks of a commit, in a fresh Arch Linux container, as root: what
# .github/workflows/ci.yml runs, and what tests it locally.
#
#     podman run --rm --cap-add NET_ADMIN -v "$PWD":/work:O docker.io/library/archlinux:base-devel /work/tools/ci.sh
#
# (`:O` keeps the container's build out of the checkout; the capability
# lets it make two network interfaces of its own, inside the container,
# for the test of local discovery on named interfaces.) It installs the
# build tools from the distribution and the pinned Rust toolchain with
# rustup, then builds the web UI and checks its types, checks the
# formatting, runs clippy, builds the documentation of the library and the
# release with the web UI, and runs the tests: those of the workspace, and
# those of the web UI, its screens in a headless Chromium against the
# daemon just built. No test may be skipped. With `--coverage` it also
# reports the line coverage of the tests of the workspace, for which
# rustup downloads the `llvm-tools` component and the tests are built and
# run once more.
set -euo pipefail
coverage=
case ${1:-} in
    '') ;;
    --coverage) coverage=1 ;;
    *) sed -n '2,18s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
esac
cd "$(dirname "$(dirname "$(realpath "$0")")")"

pacman -Syu --noconfirm --needed base-devel git rustup nodejs pnpm chromium iproute2
rustup toolchain install        # the one of rust-toolchain.toml

step() { printf '\n>> %s\n' "$*"; }

step "web UI: dependencies, types, build"
(cd web && pnpm install --frozen-lockfile && pnpm run check && pnpm build)
step "formatting"
cargo fmt --all --check
step "clippy"
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
# The library also builds without its optional part.
cargo clippy --locked -p athelion-core --no-default-features --all-targets -- -D warnings
step "documentation of the library"
RUSTDOCFLAGS="-D warnings" cargo doc --locked -p athelion-core --no-deps
step "release build"
cargo build --locked --release -p athelion-cli -p athelion-daemon --features athelion-daemon/webui
step "two network interfaces for the tests"
# Interfaces that lead nowhere, with documentation addresses: of the kind
# the host's kernel has at hand.
if ip link add athtest0 type dummy 2>/dev/null; then
    ip link add athtest1 type dummy
else
    ip link add athtest0 type veth peer name athpeer0
    ip link add athtest1 type veth peer name athpeer1
    ip link set athpeer0 up
    ip link set athpeer1 up
fi
ip addr add 192.0.2.1/24 dev athtest0
ip addr add 198.51.100.1/24 dev athtest1
ip link set athtest0 up multicast on
ip link set athtest1 up multicast on
export ATHELION_TEST_INTERFACES="athtest0 athtest1"
step "tests"
cargo test --locked --workspace --features athelion-daemon/webui
step "tests of the web UI"
# (A missing browser or daemon is an error here, not a reason to leave
# the screens out.)
CI=1 SCREENS=required ATHELION_DAEMON=$PWD/target/release/athelion-daemon pnpm --dir web test | tee web-test.log
# (Node's reporter marks its summary with `#` or with `ℹ`, by its
# version; Playwright's names skipped tests only if there are any.)
if ! grep -q -E '^(#|ℹ) skipped 0$' web-test.log || ! grep -q -E '^ +[0-9]+ passed' web-test.log || grep -q -E '^ +[0-9]+ (skipped|did not run|flaky)' web-test.log; then
    echo "tests of the web UI failed or were skipped" >&2
    exit 1
fi
rm web-test.log
if [[ -n $coverage ]]; then
    step "line coverage of the tests"
    rustup component add llvm-tools
    tools/coverage.sh
fi
