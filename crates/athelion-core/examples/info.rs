//! Prints what a torrent file says: `cargo run -p athelion-core --example info -- mock.torrent`

use athelion_core::metainfo::Metainfo;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).ok_or("usage: info <file.torrent>")?;
    let meta = Metainfo::from_bytes(&std::fs::read(path)?)?;
    let hash: String = meta.info_hash.iter().map(|byte| format!("{byte:02x}")).collect();
    println!("{} ({} bytes, info hash {hash})", meta.name, meta.total_length);
    println!("{} pieces of {} bytes, {}", meta.pieces.len(), meta.piece_length, if meta.private { "private" } else { "public" });
    for file in &meta.files {
        println!("{:>14}  {}", file.length, file.path.display());
    }
    Ok(())
}
