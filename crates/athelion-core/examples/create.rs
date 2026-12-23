//! Makes a torrent file of a file or directory:
//! `cargo run -p athelion-core --example create -- <file | directory> <new.torrent>`

use std::path::Path;

use athelion_core::create::{Options, create};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(data), Some(out)) = (args.next(), args.next()) else {
        return Err("usage: create <file | directory> <new.torrent>".into());
    };
    let options = {
        let mut it = Options::default();
        it.comment = Some("made with athelion-core".into());
        it
    };
    let torrent = create(Path::new(&data), &options, |_done, _total| std::ops::ControlFlow::Continue(()))?;
    std::fs::write(&out, torrent)?;
    Ok(())
}
