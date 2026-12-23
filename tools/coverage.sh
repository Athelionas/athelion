#!/bin/bash
# Line coverage of the tests of the workspace (`cargo test`), per source
# file.
#
#     tools/coverage.sh
#
# Needs the `llvm-tools` component of the toolchain, which reads the
# compiler's profiles: `rustup component add llvm-tools` (a download from
# static.rust-lang.org), and the web UI built (web/dist). The instrumented
# build has a target directory of its own, target/coverage, and leaves the
# ordinary one alone.
set -euo pipefail
[[ $# -eq 0 ]] || { sed -n '2,11s/^# \{0,1\}//p' "$0" >&2; exit 2; }
repository=$(dirname "$(dirname "$(realpath "$0")")")
cd "$repository"

host=$(rustc --print host-tuple)
tools=$(rustc --print sysroot)/lib/rustlib/$host/bin
[[ -x $tools/llvm-cov && -x $tools/llvm-profdata ]] || {
    echo "the llvm-tools component is missing: rustup component add llvm-tools" >&2
    exit 1
}

out=$repository/target/coverage
rm -rf "$out/profiles"
mkdir -p "$out/profiles/tests"
flags=CARGO_TARGET_${host^^}_RUSTFLAGS
flags=${flags//-/_}
export "$flags=-C instrument-coverage" CARGO_TARGET_DIR="$out"
build=(--locked --workspace --features athelion-daemon/webui)

# The test programs, and the programs the tests start, from cargo's own
# account of what it built.
mapfile -t objects < <(
    LLVM_PROFILE_FILE=$out/profiles/build-%p-%m.profraw cargo test "${build[@]}" --no-run --message-format=json 2>/dev/null |
        python3 -c '
import json, sys
for line in sys.stdin:
    try:
        message = json.loads(line)
    except ValueError:
        continue
    if message.get("executable") and (message.get("profile", {}).get("test") or message.get("target", {}).get("kind") == ["bin"]):
        print(message["executable"])'
)
[[ ${#objects[@]} -gt 0 ]] || { echo "cargo built no tests" >&2; exit 1; }
# (What the tests print is of no interest here, unless one fails.)
if ! LLVM_PROFILE_FILE=$out/profiles/tests/%p-%m.profraw cargo test "${build[@]}" --quiet > "$out/tests.log" 2>&1; then
    grep -E -A12 "^failures:|panicked at|^error" "$out/tests.log" | head -80 >&2
    exit 1
fi
arguments=()
for object in "${objects[@]}"; do arguments+=(-object "$object"); done

data=$out/profiles/merged.profdata
"$tools/llvm-profdata" merge -sparse "$out"/profiles/tests/*.profraw -o "$data"
printf '\nTests of the workspace\n\n'
"$tools/llvm-cov" report --instr-profile="$data" "${arguments[@]}" \
    --ignore-filename-regex='/\.cargo/|/rustc/|/rustlib/|/target/|/tests/' |
    awk -v root="$repository/" '
        NF >= 10 && $1 != "Filename" {
            sub(root, "", $1)
            printf "%-48s %6s lines %6s missed %8s\n", $1, $(NF-5), $(NF-4), $(NF-3)
        }'
