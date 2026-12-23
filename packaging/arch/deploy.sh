#!/bin/bash
# Builds the Arch package from this working tree, with its tests, and
# installs it on a host over SSH; the service there is restarted and checked.
# Nothing is installed if the build or a test fails.
#
#   packaging/arch/deploy.sh user@host
#
# The account needs sudo on the host. The configuration in /etc/athelion is
# left as it is (pacman keeps a changed file and puts the new one beside it
# as config.toml.pacnew).
set -eu
host=${1:?usage: deploy.sh user@host}
cd "$(dirname "$0")"
log=$(mktemp)
if ! makepkg -f > "$log" 2>&1; then
    echo "package build failed; the log is $log" >&2
    grep -E "FAILED|panicked|^error" -A8 "$log" | head -30 >&2
    exit 1
fi
grep -E "^# (tests|pass|fail|skipped)" "$log" | tr '\n' ' '; echo
rm "$log"
package=$(makepkg --packagelist | grep -v -- -debug- | head -1)
name=$(basename "$package")
scp -q "$package" "$host:/tmp/$name"
ssh "$host" "sudo pacman -U --noconfirm /tmp/$name > /dev/null && rm /tmp/$name \
    && sudo systemctl restart athelion && sleep 3 \
    && systemctl is-active athelion \
    && sudo journalctl -u athelion --no-pager -n 3 -o cat | grep -E 'API ready|listening' | sed -E 's/^[^ ]+ +//'"
