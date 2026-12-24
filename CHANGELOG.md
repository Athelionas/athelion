# Changelog

The notes of every release, newest first. Versions below 1.0 raise the minor
number for anything an operator can notice, and the patch number for fixes.
Changes that are not released yet are collected under "Unreleased".

## Unreleased

## 0.12.0

### Added

- What is done about trackers that keep failing can be chosen in the
  web UI's settings, under Network, and through the API
  (`/settings/network`: `failing`, `probe_first_minutes`,
  `probe_longest_minutes`, `probe_private`). As with the other network
  settings, what is chosen there goes before the configuration file and
  the daemon starts anew with it; settings stored by an earlier version
  leave these four as the file has them.

## 0.11.0

### Added

- A tracker that was moved a tier later for failing goes back to the
  tier it came from once it works again. Behind a tracker that answers
  it would never be asked, so it is asked on its own: first five
  minutes after it was moved, then after ten, twenty and so on up to an
  hour while it fails, and when it says once it answers. After three
  answers in a row it is back, at the end of its tier, or in a tier of
  its own where that tier was if the others have left it. One that goes
  back and is moved again waits twice as long each time. A tracker asked
  this way is told when the torrent stops. The log says at `info` level
  when a tracker goes back.
- `[trackers]` in the configuration file says what is done about
  trackers that keep failing: `failing = "promote"` (the default),
  `"demote"` (moved, and left there, as in 0.10) or `"off"` (never
  moved), with `probe_first_minutes` and `probe_longest_minutes` for
  the waits.
- The list of a torrent's trackers marks those that were moved for
  failing: a line in the web UI, `[moved a tier later for failing]` in
  `athelion remote trackers`, `moved` in the API.
- `athelion-core`: `Settings::failing_trackers` (`tracker::Failing`,
  `tracker::Moves`), `Torrent::promote_tracker`, `tracker::promote`,
  `tracker::rearrange`, and `Options::tracker_home` and
  `Options::demoted_trackers` to start a torrent with trackers moved.

### Changed

- For private torrents, a tracker is no longer asked beside the one of
  its tier that answers, so that no two trackers of a tier hear of such
  a torrent unless the first fails: neither one that failed, to see
  whether it fails again (as 0.10.0 did), nor one that was moved, to see
  whether it works again. `probe_private = true` under `[trackers]`
  allows both.
- Tiers set by hand are where the trackers belong from then on. A
  tracker that was moved for failing still goes back if the change left
  it alone: if it is before, beside and after the same others as it was.
- Trackers that 0.10.0 and 0.10.1 moved are recognised where the tiers
  kept are the torrent's own with trackers moved later, and go back
  like the others.
- `athelion-core`: `Torrent::take_tracker_moves`, which also reports
  trackers that went back, takes the place of
  `Torrent::take_demoted_trackers`.

## 0.10.1

### Fixed

- The daemon's log no longer carries what the WebRTC library says of
  every connection it makes and ends (about ten lines each, at `info`
  level, since 0.9.0). Of the libraries the daemon uses, the log now
  has warnings and errors only, unless `RUST_LOG` asks for more.

## 0.10.0

### Changed

- A tracker whose announce failed is tried last in its tier from then
  on, after those not tried yet; the one that answers is tried first, as
  before. The list of a torrent's trackers shows each tier in that
  order: the tracker that works first, those that failed last.
- A tracker that fails three times in a row is moved to the end of the
  next tier, if there is one, and the daemon keeps it there over a
  restart. Beside the tracker of a tier that answers, one that failed is
  asked once more at each announce until it answers again or has left
  the tier. The log says at `info` level when a tracker is moved.
- In the web UI, the arrows beside a tracker move it out of a tier it
  shares into one of its own, as before, and from a tier of its own into
  the neighbouring one, where they exchanged the two tiers before. Every
  arrangement of tiers can so be reached with the arrows, without the
  text editor.

- Building needs Rust 1.88 or later (1.85 before): the `time` crate,
  which the WebRTC implementation brings in, is taken in its version
  0.3.47, which closes GHSA-r6v5-fh4h-64xc (a parser of dates that
  could be made to exhaust the stack; nothing here hands it input).

### Added

- In the library: `Torrent::demote_tracker`,
  `Torrent::take_demoted_trackers` and `tracker::demote`.

### Fixed

- With WebRTC peers, a second connection to a peer the daemon is already
  connected with is no longer made. Clients that take a new name for
  every connection, as libtorrent does, could end up with several
  connections to the daemon at once and be sent the same data on each.

## 0.9.0

### Added

- Peers in browsers: with `[peers] webrtc = true`, or "WebRTC peers" in
  the settings, the daemon meets peers over WebRTC data channels, as
  WebTorrent clients and browsers speak. They are introduced by the
  WebSocket trackers of a torrent (`ws://` and `wss://` addresses), which
  were left alone until now and still are with the option off, as it is
  by default. The connections use the UDP port with the same number as
  the peer port, beside uTP and the DHT, so no other port has to be
  opened. Addresses that such peers name are held to the address policy
  like all others, names among them are not looked up, and an address of
  this host on a private network is not told to them. Behind a router,
  peers are told the public address the DHT's nodes see, with the port
  that is passed on. A magnet link gets its metadata from such peers too.
  `athelion download` takes `--webrtc` and counts the peers it has over
  WebRTC.
- The list of peers says of a connection that it runs over WebRTC, and the
  API's peers carry `webrtc`.
- In the library: `session::Settings::webrtc`, `torrent::PeerInfo::webrtc`,
  and the `webrtc` feature, on by default, which a build can leave out
  together with the WebRTC implementation it brings in.

### Changed

- `tracker::check_url` accepts the addresses of WebSocket trackers where
  the library is built with its `webrtc` feature. A torrent's tracker of
  that kind is shown as not used while WebRTC peers are switched off.
- The build takes about seventy more crates, those of the WebRTC
  implementation (`rtc`), which a package build fetches like the others.

## 0.8.1

### Changed

- uTP sends up to eight packets with one system call where the system
  can take them as one stretch (UDP segmentation offload, Linux 4.18
  and later), and reads what waits at the socket together. Sending
  over uTP took about a third of the processor time for it in a
  measurement between two hosts; receiving is unchanged. Where the
  system does not offer it, packets go one by one as before.

### Fixed

- A torrent made in the web UI and added at once was shown as done an
  instant before it was known whether it could be added: a page that
  looked just then showed neither "added" nor the reason why not.

## 0.8.0

### Added

- `encryption = "handshake"` ("Preferred, handshake only" in the web
  UI): as `"prefer"`, but both the cipher and the plain stream are
  offered to a peer, and of a peer's offer of both the plain stream is
  taken. The handshake stays obfuscated, so which torrent a connection
  is for stays hidden; the data itself is then sent in the clear and
  costs no cipher, which at high rates is what takes the most processor
  time. A peer that insists on the cipher gets it. Not the default.

### Fixed

- A peer named by hand for a torrent that was paused or was still
  being checked (as one added a moment before is) was accepted and
  forgotten. It is now called on when the torrent starts, or when the
  check is over.

## 0.7.3

### Added

- `port_mapping_gateway` in the settings file names the router to ask
  for the port mapping, by NAT-PMP, where it is not the one the default
  route goes through.

### Fixed

- A port mapping was not given up when the daemon started anew after a
  change of the network settings: with port mapping switched off in the
  web UI, the port stayed open at the router until the mapping lapsed,
  within an hour. The router is now told before the daemon starts anew
  or stops.

## 0.7.2

### Changed

- Obfuscated connections take about two fifths less processor time for
  their cipher: the loop no longer waits, at every byte, for the byte
  before it to reach memory.

### Fixed

- Web UI: a key pressed in the instant after a dialog closed was not
  acted on.

## 0.7.1

### Changed

- Web UI: the heading of the settings, with its button to close them,
  stays in view while they scroll. Fields that cannot be changed for the
  moment are dimmed. A number that is refused is refused with its range.
  A label that exists already is said to exist when it is added again.
  In a narrow list the percentage stands beside the state and the name
  has the room of its column; the form that labels several torrents
  keeps inside the window.
- API tokens made in the same second are listed by name.

### Fixed

- Torrents added within the same second could take each other's place
  in the queue; they now queue in the order they were added.

## 0.7.0

### Added

- Torrents can be made of data on the server in the web UI ("Make a
  torrent" in the toolbar and the command palette) and through the API
  (`/api/v1/creations`): of a file or directory inside the download
  locations, in the v1, v2 or hybrid format, with trackers in tiers, web
  seeds, comment, source and the private flag. The finished file can be
  downloaded and the torrent added for seeding at once. One torrent is
  hashed at a time; the making can be stopped.
- `GET /api/v1/directories?files=true` lists the files of a directory
  beside its subdirectories.
- Every feature of the web UI is tested in a browser with Playwright,
  in both themes and at three widths, with checks for text that is cut
  off, lies outside its box or has too little contrast.
- On a narrow screen the list can be put in order with a control of
  its own, as its column headings are not shown there.

### Changed

- On a narrow screen the header of the web UI takes two rows, so that
  the filters and the rates are no longer cut off.
- Faint labels of the dark theme are lighter and can be read.
- The library `athelion-core` has a new shape, meant to last; programs
  that use it must be adapted:
  - Types of settings, options and views, and the enums that may gain
    members, are non-exhaustive. `torrent::Options::new(dir)` makes
    options; `dht::Config::new`, `tracker::Policy::with_private_addresses`
    and `torrent::Progress::new` exist for the same reason.
  - `InfoHashes` holds the hashes of a torrent or a magnet link
    (`Metainfo::hashes`, `Magnet::hashes`) in place of separate fields.
  - Files are prioritised with one list, `Options::file_priorities` and
    `Torrent::set_file_priorities`, of `torrent::Priority`.
    `Options::web_seeds` takes the place of the torrent's own web seeds.
  - `create::create` reports `create::Progress` and returns
    `create::Created`: the file and its hashes.
  - `Torrent::info_hash` and `Torrent::metainfo` are new;
    `Torrent::absent` gives a `Bitfield`; `wait_complete` takes `&self`.
    What a program tells a torrent is carried out in the order given and
    is not dropped while the torrent is busy.
  - `dht::Config::default()` names no bootstrap host. The commonly used
    ones, run by third parties, are `dht::Config::public_bootstrap()`.
  - `Encryption` and `RateGroup` are found under `session`. The storage
    of a torrent, the encoding of resume data, the obfuscation module
    and the handshake's reserved bytes are no longer public;
    `wire::Handshake::new` makes a handshake, `storage::Open` says how a
    file is opened, and `Metainfo::answer_hash_request` is the new name
    of `Metainfo::hashes`.
  - Errors expose no type of another library: `tracker::Error::Http`
    carries a status and a message.
- The peer id carries the version of the release.
- Less processor time for a transfer: an obfuscated connection no
  longer encrypts the same bytes again when the socket is full, and
  packets of a uTP connection that arrive together are acknowledged
  together. Choosing the next block of a piece no longer looks through
  the blocks already asked for, which weighed on torrents with large
  pieces.
- With `encryption = "allow"` a peer that offers both an obfuscated and
  a plain stream is given the plain one after the obfuscated handshake,
  which spares the cipher. "prefer" and "require" are as before.
- A torrent file saved from the web UI or the API is named after the
  torrent.
- Messages about a tracker that cannot be reached are plainer.
- In the web UI, messages of the daemon begin with a capital letter and
  are shown above an open dialog; Escape empties the search; a magnet
  link without its metadata says "Not known yet" where sizes would be.

### Fixed

- A torrent in the v2 or hybrid format made of a directory that holds
  one file of the directory's own name was read as a single file, and
  could not be downloaded into the directory it was made of.
- A directory lying where a file of a torrent belongs is reported as
  that; on some file systems the message spoke of a larger file.
- Web UI: a folder was renamed with the wrong path; a refused move
  closed its form; a port below 1024 was sent to the daemon instead of
  being refused in the dialog; marks stayed on torrents that had been
  removed; and a number of places where text or controls were cut off,
  overlapped or drawn out of shape, mostly at narrow and middling
  widths (the sign-in box to tick, the toolbar beside the details, the
  lists of labels and tokens, paths in the directory picker, the axis
  of the rate history).

## 0.6.1

### Changed

- The Arch package of a release carries the time of the tag's commit as
  its build date. With that, both files of a release can be built again
  from the tag (`packaging/ci.sh`) and compared byte for byte with the
  published ones.

## 0.6.0

### Added

- `athelion remote log [--warnings]` shows what the daemon logged since
  it started.
- A file named `*.magnet` in the watched directory is added like a
  torrent file, for the magnet link on its first line.
- The list of peers says which peers of a torrent with both kinds of
  hashes are of its other swarm (API field `other_swarm`, web UI, CLI).
- `harness/run.sh units` tests the systemd unit as the package installs
  it, sandbox included, in a virtual machine; `tools/coverage.sh` reports
  the line coverage of the tests. The checks of a commit run both.

### Changed

- Torrents made by `athelion create` and the library name the files
  without data too, in all three formats. Before, such files were left
  out, so a torrent of a directory did not bring back every file of it.
- With `reserve_space`, a file that is chosen later has its room set
  apart when it is chosen, not at the next start.
- Renaming a file to where another torrent keeps one is refused, also
  while that torrent has not made its file yet.
- The times at which the web UI's files were built are no longer
  recorded in the daemon, so that two builds of one commit can be the
  same byte for byte.

### Fixed

- Hole punching with libtorrent and clients that write its messages the
  same way: a rendezvous or connect message without the trailing error
  code was thrown away, so this client neither relayed such a request
  nor answered it. Seen with libtorrent 2.1.3 between two routers that
  translate addresses, in both roles.
- No rendezvous is asked for with a peer that is already connected, nor
  again with this host's own address once a relay has said it is ours.

## 0.5.3

### Changed

- A limit on connections that is lowered while the daemon runs closes
  the connections beyond it within ten seconds, those first of which
  nothing is asked. Before, they stayed until they ended by themselves.

## 0.5.2

### Fixed

- Hole punching: a peer that was told to connect while an attempt of its
  own at the same peer was still under way ignored the word. It now
  opens the way at once and connects back when its attempt has failed.
  Seen between two routers that translate addresses, where release 0.4.0
  never connected the two peers.
- Local discovery on named interfaces uses sockets bound to each of
  them, so that what is said on another interface is not heard over
  IPv6 either.

### Changed

- The checks of a commit make two network interfaces in their container
  and run the test of local discovery on named interfaces, which did
  nothing there before. `tools/ci.sh` therefore needs
  `--cap-add NET_ADMIN` when run with podman.

## 0.5.1

### Fixed

- Renaming files of a torrent is recorded before it is carried out. A
  daemon that ended in the middle of it finds each file where it is at
  the next start, instead of looking for all of them under the old
  paths.

## 0.5.0

### Changed

- A change of the encryption mode, of the number of connections, or of
  whether uTP comes before TCP is taken while the daemon runs; it no
  longer starts anew for these. They hold for connections made from then
  on. In the library: `Session::set_encryption`,
  `Session::set_max_connections`, `Session::set_utp_first`.
- Hole punching (BEP 55): a peer that asked for a rendezvous and did not
  get through within eight seconds is now connected to from this side as
  well, over uTP. This is meant for peers behind routers that the one
  direction alone does not get through; it was not tried against such a
  router.

### Added

- A download that receives nothing can give up its place among the
  downloads allowed at once: with "Give up a place after" in the settings
  of the web UI, `athelion remote queue-stalled <minutes>`, or
  `queue_stalled_minutes` in `PUT /api/v1/settings`, the next in line
  starts beside it after that many minutes, and it has its place back
  when data comes. Off unless set.
- `[peers] local_discovery_interfaces` in the configuration file names
  the network interfaces local discovery announces and listens on. On a
  host with several, such as a router, it otherwise uses the interface of
  the default route, which is rarely the local network. In the library:
  `session::Settings::local_discovery_interfaces`.

## 0.4.0

### Added

- Files and folders of a torrent can be given other paths below its
  download directory: with the pencil beside each in the details of the
  web UI, with `athelion remote rename <id> <path> <new path>`, or with
  `POST /api/v1/torrents/{id}/rename`. The data goes along on disk and
  nothing is replaced; the torrent goes on without a check. Peers and web
  seeds are still told the names the torrent itself has.

### Changed

- In the library, `metainfo::FileEntry` has a new field, `origin`: the
  path the torrent gives a file that is kept under another one
  (`Metainfo::placed`). Code that builds a `FileEntry` by hand has to
  name it.

## 0.3.0

### Added

- `athelion create --format <v1 | v2 | hybrid>` writes torrent files in
  BitTorrent v2 alone, or in both versions at once, besides the first
  version, which stays the default. A torrent with both has padding
  between its files, so that each begins with a piece; older and newer
  clients read it, each as a swarm of its own. In the library:
  `create::Options::format`.

## 0.2.0

### Added

- The order in which downloads take their turn can be set by hand when
  "Downloads at once" limits them: a torrent is moved to the front, up,
  down or to the back with the commands of the web UI (Ctrl+K), with
  `athelion remote queue-move <id> <top | up | down | bottom>` or with
  `POST /api/v1/torrents/{id}/queue`. A waiting torrent shows its place;
  the place is kept while a torrent is paused, and a torrent added later
  goes after those that have one.

## 0.1.0

The first release: a BitTorrent client for servers in pure Rust, with a
daemon, an HTTP API, a web UI embedded in the daemon, and a command-line
tool.

### Added

- **Protocol.** Torrent files and magnet links (also `ws`, `xs`, `so` and
  `x.pe`); BitTorrent v1, v2 and hybrid torrents, the latter in both of
  their swarms; trackers over HTTP(S) and UDP with tiers and scrape; the
  DHT over IPv4 and IPv6; peer exchange; local peer discovery; web seeds;
  the fast extension; uTP beside TCP, with hole punching; obfuscation of
  peer connections (`allow`, `prefer`, `require`); port mapping with
  NAT-PMP and UPnP.
- **Torrents.** Selection of files and three priorities; download in order
  and first and last pieces first; re-checking; moving of the data; a
  directory for incomplete downloads; a watched directory; a download
  queue; seeding limits by ratio, time and inactivity; one label with shared limits,
  a colour and a directory, and several tags; peers added by hand.
- **Limits.** Rates for everything, per label, per torrent and per peer;
  alternative rates on a schedule; a limit on connections; banned
  addresses and ranges.
- **Daemon.** State in one database; one account with an Argon2id password
  hash, sessions that end when unused, and revocable API tokens; HTTPS
  with a certificate of its own or behind a reverse proxy; a program run
  when a download completes (`on_complete`, configuration file only);
  room reserved for files at the start (`reserve_space`); an anonymous
  mode (`[peers] anonymous`).
- **Web UI.** The list with search, filters by state, label and tag, and
  actions on several torrents; details with files, peers, trackers, web
  seeds and rates; charts of the transfer rates and totals; the settings,
  including the network's; the last lines of the log; a command palette
  and keyboard shortcuts; a light and a dark theme.
- **Command line.** `athelion` downloads, shows and creates torrents by
  itself, and `athelion remote` manages a running daemon with a token.
- **Library.** `athelion-core` is the protocol engine as a crate of its
  own; its interface is not stable yet.
- **Packaging.** An Arch Linux package with a hardened systemd unit and a
  dedicated user, and an archive of the programs for other x86-64
  distributions with glibc.
