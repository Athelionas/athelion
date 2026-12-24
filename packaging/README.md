# Installing Athelion on Arch Linux

## Install

Take the package of a release from the repository's releases page and
install it with `pacman -U`, or build it from a checkout (the commit that
is checked out; uncommitted changes are not packaged):

```sh
cd packaging/arch
makepkg --syncdeps --clean
sudo pacman -U athelion-*.pkg.tar.zst
```

The package installs the `athelion` and `athelion-daemon` binaries, a
hardened systemd unit, a dedicated `athelion` system user and the
configuration file `/etc/athelion/config.toml`.

## First start

```sh
sudo -u athelion athelion-daemon set-password
sudo systemctl enable --now athelion
```

The web UI listens on `127.0.0.1:8080` only. From another machine, the
simplest secure access is an SSH tunnel:

```sh
ssh -L 8080:127.0.0.1:8080 <server>
```

Then open <http://127.0.0.1:8080>.

A known password is changed in the web UI. A forgotten one is replaced
with the same command, whether or not the service runs: a running daemon
takes the new password over a socket in its state directory
(`admin.sock` in the state directory, `/var/lib/athelion/state`), which only the `athelion` user and root
can reach. Every sign-in ends with it.

```sh
sudo -u athelion athelion-daemon set-password
```

## HTTPS

Without a certificate the daemon speaks plain HTTP and must not be exposed
beyond loopback. There are two ways to serve it over HTTPS.

### With a certificate of its own

Place the certificate chain and the private key where the service user can
read them, and nobody else can read the key:

```sh
sudo install -d -m 750 -o root -g athelion /etc/athelion/tls
sudo install -m 644 -o root -g athelion fullchain.pem /etc/athelion/tls/
sudo install -m 640 -o root -g athelion privkey.pem /etc/athelion/tls/
```

Set `tls_certificate` and `tls_key` in the `[api]` section, change `listen`
to the address to serve on, and restart the service. The daemon then
answers HTTPS only (TLS 1.2 and 1.3) and marks the session cookie `Secure`.
After the certificate has been renewed, `sudo systemctl reload athelion`
makes the daemon read it again without interrupting transfers; if the new
files cannot be used, the certificate in use is kept and a warning is
logged. The tool that obtains and renews the certificate is outside the
scope of this package (any third-party ACME client or certificate service
requires a compliance review before use in a government project).

The daemon sends a `Strict-Transport-Security` header only with `hsts = true`
in the `[api]` section, because that header applies to every service on the
same host name.

### Through a reverse proxy

Put a TLS-terminating reverse proxy in front of the daemon, keep the `Host` header
unchanged (the daemon compares it with `Origin`), allow WebSocket upgrades
for `/api/v1/events`, and set `secure_cookies = true` in the configuration.
List the proxy's address in `trusted_proxies` (for a proxy on the same host,
`["127.0.0.1"]`), so that failed logins are counted per client and not all
against the proxy. Do this only if the proxy sets `X-Forwarded-For` itself.
With Caddy, for example (any third-party proxy requires a compliance review
before use in a government project):

```
torrents.example.org {
    reverse_proxy 127.0.0.1:8080
}
```

## Firewall

Incoming BitTorrent connections use port 6881 by default (`[peers] listen`):
TCP for peers and UDP for the DHT and for peers that use uTP. Open both in the firewall and forward
them on the router.
The API port must stay closed to the outside.

With `port_mapping = true` the daemon asks the router to forward the port
itself (NAT-PMP, to the default gateway, UDP port 5351; where that gets
no answer, UPnP: a search on the local network, UDP port 1900, and HTTP
requests to the default gateway on the port it names). This is off by
default: it changes the router's configuration and exposes the port to the
Internet, which on a managed network is a decision for whoever is
responsible for that network.

With `webrtc = true` the daemon also meets peers over WebRTC: browsers and
other WebTorrent clients, which the WebSocket trackers of a torrent
(`ws://` and `wss://` addresses) introduce. These connections use the UDP
port with the same number as the peer port, which is open already where
uTP or the DHT is in use; no other port is needed. The option is off by
default: with it, such trackers are contacted and learn this host's
address like any other tracker, and the peers they introduce are sent
connectivity checks at the addresses they name, as far as the address
policy allows those. Behind a router the daemon tells peers the public
address that the DHT's nodes see, so the DHT should be on there.

With `local_discovery = true`, UDP port 6771 (IPv4 and IPv6) must accept datagrams from the
local network as well; it is not to be forwarded on the router. The option
is off by default because it shows every host on that network which
torrents are in use.

## Where files go

| Path | Purpose | Access |
|---|---|---|
| `/var/lib/athelion/downloads` | Downloaded data | `athelion` user and group |
| `/var/lib/athelion/state` | Database | `athelion` user only |
| `/etc/athelion/config.toml` | Configuration | Preserved on upgrade |

To read downloads as another user, add that user to the `athelion` group.

The service may write only below `/var/lib/athelion`. To download somewhere
else, change `download_dir`, make the directory writable for the `athelion`
user, and allow it in the sandbox:

```sh
sudo systemctl edit athelion
```

```ini
[Service]
ReadWritePaths=/srv/torrents
```

## On a router

If the host is also the router and its firewall masquerades with random
source ports (`masquerade random` in nftables), the daemon's own UDP
packets leave from another port every time, and the DHT and uTP peers
learn a port nothing listens on. A rule before the general one keeps the
port, here for the peer port 51413:

```
oifname "ppp0" udp sport 51413 masquerade;
oifname "ppp0" masquerade random;
```

The peer port itself has to be accepted from outside, over TCP and UDP,
for both address families.

## Keeping a host up to date

`packaging/arch/deploy.sh user@host` builds the package from the working
tree, with its tests, installs it on the host over SSH and restarts the
service. Nothing is installed if the build or a test fails.

## Building for another architecture

`CARCH=aarch64 makepkg -f` builds the package for 64-bit ARM on an x86-64
machine. It needs the Rust target (`rustup target add
aarch64-unknown-linux-gnu`), `clang`, `lld` and `llvm`, a root file system
of the target to link against (below called the sysroot; the glibc and
gcc-libs of Arch Linux ARM, unpacked, are enough), and for the tests
`qemu-user`. With `SYS` naming the sysroot:

```sh
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=--target=aarch64-linux-gnu -C link-arg=--sysroot=$SYS -C link-arg=-fuse-ld=lld -C link-arg=-L$SYS/lib -C link-arg=-B$SYS/lib"
export CC_aarch64_unknown_linux_gnu=clang
export CFLAGS_aarch64_unknown_linux_gnu="--target=aarch64-linux-gnu --sysroot=$SYS"
export AR_aarch64_unknown_linux_gnu=llvm-ar
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER="qemu-aarch64 -L $SYS"
export ATHELION_TEST_RUNNER="qemu-aarch64 -L $SYS"
CARCH=aarch64 makepkg -f
```

The tests then run under the emulator. A package built this way was
installed and run on Arch Linux ARM in an emulated machine; on hardware it
has not been. Software taken from Arch Linux ARM, like any third-party
source, is subject to the review your organisation requires before use.

## Trying it in a container

The package can be tried in a rootless podman container that runs systemd,
without touching the host:

```sh
podman run -d --name athelion --systemd=always \
  -p 127.0.0.1:8080:8080 -p 6881:6881 -p 6881:6881/udp \
  -v athelion-data:/var/lib/athelion -v "$PWD/packaging/arch:/pkg:ro" \
  docker.io/library/archlinux:latest /sbin/init
podman exec athelion pacman -U --noconfirm /pkg/athelion-0.11.0-1-x86_64.pkg.tar.zst
podman exec athelion sed -i 's/^listen = "127.0.0.1:8080"/listen = "0.0.0.0:8080"/' /etc/athelion/config.toml
podman exec -it athelion runuser -u athelion -- athelion-daemon set-password
podman exec athelion systemctl enable --now athelion
```

Inside the container the API must listen on all addresses to be reachable;
the `-p 127.0.0.1:8080:8080` mapping keeps it on the host's loopback. A
container cannot apply every sandbox setting of the unit.

## A container image

`packaging/container/Containerfile` builds an image with the daemon and
its web UI, run by an unprivileged user (the base images come from a public
registry and require a compliance review before use in a government
project):

```sh
podman build -f packaging/container/Containerfile -t athelion .
podman volume create athelion-data
podman run --rm -it -v athelion-data:/var/lib/athelion athelion \
  --config /etc/athelion/config.toml set-password
podman run -d --name athelion-daemon \
  -p 127.0.0.1:8080:8080 -p 6881:6881 -p 6881:6881/udp \
  -v athelion-data:/var/lib/athelion athelion
```

The database, the password hash and the downloads are on the volume. To
change the configuration, mount a file over `/etc/athelion/config.toml`.
Keep the API port on the host's loopback unless a certificate is configured
(see HTTPS above).

## Logs

```sh
journalctl -u athelion -f
```
