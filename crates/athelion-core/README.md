# athelion-core

A BitTorrent protocol engine in Rust: the library the Athelion client and
daemon are built on, usable by other programs in the same way.

- Torrent files (BEP 3, 12, 19, 27, 47) and BitTorrent v2 (BEP 52), magnet
  links (BEP 9, 53), making torrent files of data.
- Trackers over HTTP(S) and UDP (BEP 15), the DHT over IPv4 and IPv6
  (BEP 5, 32, 42), peer exchange (BEP 11), local discovery (BEP 14).
- Peer connections over TCP and uTP (BEP 29) with protocol encryption,
  the fast extension (BEP 6), hole punching (BEP 55), web seeds.
- Piece selection, verification, storage, resume data, rate limits, file
  selection and priorities.

There is no `unsafe` code in the crate, and what arrives from the network
or from a torrent file is validated before it is used. TLS for HTTPS
trackers and web seeds comes from `rustls` with `ring`.

## Use

```toml
[dependencies]
athelion-core = { path = "crates/athelion-core" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```rust,no_run
use athelion_core::metainfo::Metainfo;
use athelion_core::session::{Session, Settings};
use athelion_core::torrent::Options;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let meta = Metainfo::from_bytes(&std::fs::read("mock.torrent")?)?;
    let session = Session::bind("0.0.0.0:6881".parse()?, Settings::default()).await?;
    let mut torrent = session.add(meta, Options { download_dir: "downloads".into(), ..Options::default() })?;
    torrent.wait_complete().await?;
    torrent.stop().await;
    Ok(())
}
```

The examples directory has three programs: `info` reads a torrent file,
`download` fetches a torrent or magnet link and reports its progress, and
`create` makes a torrent file. `cargo doc -p athelion-core --open` shows
the whole interface; every public item is documented, and the build warns
about one that is not.

## What to know before using it

- **What a session contacts.** With the default settings a session joins
  the DHT through bootstrap hosts run by third parties, which learn the
  host's address, and it tells trackers, DHT nodes and peers which
  torrents it has. `Settings::dht` set to `None` keeps it out of the DHT.
  Whoever deploys a program built on this crate is responsible for what
  that means under the rules that apply to them, data protection included:
  the addresses of peers are personal data in the sense of the GDPR.
- **Trackers on private addresses are refused** unless the `Policy` given
  allows them, so that a torrent file cannot make the host call services
  on its own network.
- **The interface is not stable yet.** The version is 0.1; names and
  signatures change between versions while the client built on it grows.
  The crate is not published on a registry.
- **Peers in browsers** (WebTorrent: WebRTC data channels, with peers
  introduced by WebSocket trackers) are met where `Settings::webrtc` is
  set. That part is the crate's `webrtc` feature, on by default; it
  brings in the `rtc` crate and about seventy others, and a build without
  it (`default-features = false`) leaves them out.
- **Not supported:** proxies, and super-seeding.

## Licence

GPL-3.0-or-later. A program that links this library is a combined work
under that licence.
