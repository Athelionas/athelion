//! Downloads a torrent file or magnet link into a directory and stops when it is complete:
//! `cargo run -p athelion-core --example download -- <file.torrent | magnet-link> <directory>`

use std::time::Duration;

use athelion_core::magnet::Magnet;
use athelion_core::metainfo::Metainfo;
use athelion_core::session::{Session, Settings};
use athelion_core::torrent::{Options, State};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(source), Some(dir)) = (args.next(), args.next()) else {
        return Err("usage: download <file.torrent | magnet-link> <directory>".into());
    };

    // One session serves any number of torrents on one port.
    let session = Session::bind("0.0.0.0:6881".parse()?, Settings::default()).await?;
    let options = Options::new(dir);
    let torrent = if source.starts_with("magnet:") {
        session.add_magnet(Magnet::parse(&source)?, options)?
    } else {
        session.add(Metainfo::from_bytes(&std::fs::read(&source)?)?, options)?
    };

    // The progress is a watch channel: read it whenever it suits.
    let progress = torrent.progress();
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let now = progress.borrow().clone();
        match now.state {
            State::Metadata => println!("fetching the metadata from {} peers", now.peers),
            State::Checking => println!("checking what is there already"),
            State::Downloading => println!("{} of {} pieces, {} peers", now.pieces_done, now.pieces_total, now.peers),
            State::Seeding => break,
            State::Error => return Err(now.error.unwrap_or_default().into()),
            // A state of a later version of the library.
            other => println!("{other:?}"),
        }
    }
    println!("complete");
    torrent.stop().await;
    Ok(())
}
