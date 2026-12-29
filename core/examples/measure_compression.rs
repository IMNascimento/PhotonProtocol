//! Measure PhotonProtocol's payload compression and check byte-for-byte recovery.
//! Run from the workspace root with
//! `cargo run --release -p photon-core --example measure_compression -- "photo.png"`.

use std::env;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::time::Instant;

use photon_core::file::{compress, decompress};

fn measure(path: &Path) -> Result<(), Box<dyn Error>> {
    let original = fs::read(path)?;

    // Keep disk access and the integrity check outside the timed section.
    let start = Instant::now();
    let (algorithm, packed) = compress(&original);
    let elapsed = start.elapsed();

    let restored = decompress(algorithm, &packed, original.len())?;
    if restored != original {
        return Err("restored bytes differ from the original file".into());
    }

    let saved = if original.is_empty() {
        0.0
    } else {
        100.0 * (1.0 - packed.len() as f64 / original.len() as f64)
    };

    println!("File          {}", path.display());
    println!("Algorithm     {algorithm:?}");
    println!("Original      {} bytes", original.len());
    println!("Payload       {} bytes", packed.len());
    println!("Saved         {saved:.2}%");
    println!("Compression   {elapsed:.2?}");
    println!("Integrity     OK (byte for byte)");
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut paths = env::args_os().skip(1).peekable();
    if paths.peek().is_none() {
        return Err("usage: measure_compression FILE [FILE ...]".into());
    }
    for path in paths {
        let path = Path::new(&path);
        measure(path).map_err(|err| format!("{}: {err}", path.display()))?;
    }
    Ok(())
}
