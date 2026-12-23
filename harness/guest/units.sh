#!/bin/bash
# Test of packaging/systemd/athelion.service, run under systemd in the test
# VM by harness/run.sh units: the daemon must do its work inside the
# sandbox of the unit, as its own user, with the settings of
# /etc/athelion/config.toml. A peer in a network namespace of its own
# gives it a torrent and takes it back:
#
#   VM (systemd, athelion.service) ── lan0 ═ eth0 ── peer (the CLI)
set -uo pipefail
cd "$(dirname "$0")"
API="python3 $PWD/api.py"
HERE=192.0.2.1
PEER=192.0.2.2
PASSWORD='a mock password for the test'
LATER='another mock password, set later'
p() { ip netns exec peer "$@"; }
as_service() { setpriv --reuid athelion --regid athelion --init-groups "$@"; }

failures=0
step() {
    local name=$1 log
    shift
    log=$(mktemp)
    if "$@" >"$log" 2>&1; then
        printf '  %-40s pass\n' "$name"
    else
        printf '  %-40s FAIL\n' "$name"
        sed 's/^/    | /' "$log" | tail -15
        failures=$((failures + 1))
    fi
    rm -f "$log"
}

ip netns add peer
p ip link set lo up
ip link add lan0 type veth peer name eth0 netns peer
ip addr add $HERE/24 dev lan0
ip link set lan0 up
p ip addr add $PEER/24 dev eth0
p ip link set eth0 up

# The package if packaging/arch holds one built since the programs of the
# checkout were, else those programs and the files of the checkout, put
# where the package puts them.
package=$(ls -t /work/packaging/arch/athelion-[0-9]*.pkg.tar.zst 2>/dev/null | head -1)
if [[ -n $package && $package -nt /work/target/release/athelion-daemon ]]; then
    echo "== the package $(basename "$package")"
    pacman -U --noconfirm "$package" >/tmp/package-install.log 2>&1 || { cat /tmp/package-install.log; exit 1; }
else
    echo "== the unit and the programs of the checkout"
    install -D -m 0755 -t /usr/bin /work/target/release/athelion /work/target/release/athelion-daemon
    install -D -m 0644 /work/packaging/systemd/athelion.service /usr/lib/systemd/system/athelion.service
    install -D -m 0644 /work/packaging/systemd/sysusers.conf /usr/lib/sysusers.d/athelion.conf
    install -D -m 0644 /work/packaging/systemd/tmpfiles.conf /usr/lib/tmpfiles.d/athelion.conf
    install -D -m 0644 /work/packaging/config.toml /etc/athelion/config.toml
    systemd-sysusers athelion.conf
    systemd-tmpfiles --create athelion.conf
fi
# The one thing an administrator without a network changes: no DHT, whose
# first nodes are named by host names that nothing here resolves.
sed -i '/^\[dht\]/,/^\[/ s/^enabled = true/enabled = false/' /etc/athelion/config.toml
systemctl daemon-reload

# What the peer has: 3 MiB that are not zeros, and a torrent of them.
mkdir -p /tmp/seed /tmp/taken /tmp/other
head -c 3145728 /dev/urandom >/tmp/seed/mock-data.bin
head -c 1000 /dev/urandom >/tmp/other/mock-other.bin
athelion create /tmp/seed/mock-data.bin /tmp/mock.torrent >/dev/null
athelion create /tmp/other/mock-other.bin /tmp/other.torrent >/dev/null

unprivileged() {
    local pid
    pid=$(systemctl show -p MainPID --value athelion)
    [[ $(ps -o euser= -p "$pid" | tr -d ' ') == athelion ]] && ! grep -q '^CapEff:\s*0*[1-9a-f]' "/proc/$pid/status"
}
web_ui() {
    python3 -c 'import urllib.request; page = urllib.request.urlopen("http://127.0.0.1:8080/", timeout=5).read().decode(); assert "Athelion" in page'
}
not_from_outside() { # the API listens on the loopback interface alone
    ! p python3 -c "import socket; socket.create_connection(('$HERE', 8080), timeout=2)"
}
whole() { cmp /tmp/seed/mock-data.bin "$1"; }
given_back() { # the peer takes the torrent from the daemon, into an empty directory
    p timeout 60 athelion download --no-dht --no-resume --listen $PEER:6882 /tmp/mock.torrent /tmp/taken $HERE:6881 &
    local taker=$!
    for _ in $(seq 1 240); do cmp -s /tmp/seed/mock-data.bin /tmp/taken/mock-data.bin && break; sleep 0.25; done
    kill $taker 2>/dev/null
    wait $taker 2>/dev/null
    whole /tmp/taken/mock-data.bin
}
# The wrong passwords this test tried are what the log may warn of, and must.
no_complaints() { ! journalctl -u athelion --no-pager | grep -v 'failed password check' | grep -E ' (WARN|ERROR) |denied|SIGSYS|core dumped'; }
wrong_passwords_logged() { [[ $(journalctl -u athelion --no-pager | grep -c 'WARN .*failed password check') -eq 2 ]]; }
stopped_cleanly() {
    systemctl stop athelion && [[ $(systemctl show -p Result --value athelion) == success && $(systemctl show -p ExecMainStatus --value athelion) == 0 ]]
}
new_password() { printf '%s\n' "$LATER" | as_service athelion-daemon --config /etc/athelion/config.toml set-password; }

step password_set sh -c "printf '%s\n' '$PASSWORD' | setpriv --reuid athelion --regid athelion --init-groups athelion-daemon --config /etc/athelion/config.toml set-password"
step start systemctl start athelion
sleep 1
step active systemctl is-active athelion
step unprivileged unprivileged
step web_ui web_ui
step api_guarded $API guarded "$PASSWORD"
step api_not_from_outside not_from_outside
# The peer seeds what it has; the daemon is told of it and takes it.
p athelion download --no-dht --no-resume --listen $PEER:6881 /tmp/mock.torrent /tmp/seed >/tmp/seeder.log 2>&1 &
seeder=$!
sleep 1
step torrent_taken_from_a_peer $API fetch "$PASSWORD" /tmp/mock.torrent $PEER:6881
step data_whole whole /var/lib/athelion/downloads/mock-data.bin
step data_is_the_services test "$(stat -c '%a %U' /var/lib/athelion/downloads/mock-data.bin)" = "640 athelion"
kill $seeder 2>/dev/null
wait $seeder 2>/dev/null
step torrent_given_to_a_peer given_back
step directory_outside_refused $API outside "$PASSWORD" /etc /tmp/other.torrent
step nothing_written_outside test ! -e /etc/mock-other.bin
step password_changed_while_running new_password
step old_password_refused $API refused "$PASSWORD"
step restart systemctl restart athelion
sleep 1
step torrent_kept $API seeding "$LATER"
step state_is_private test "$(stat -c '%a %U' /var/lib/athelion/state)" = "700 athelion"
step no_complaints no_complaints
step wrong_passwords_logged wrong_passwords_logged
step stopped_cleanly stopped_cleanly
echo "== exposure, as systemd rates the unit"
systemd-analyze security athelion --no-pager 2>/dev/null | tail -1
echo "== $failures failure(s)"
[[ $failures -eq 0 ]]
