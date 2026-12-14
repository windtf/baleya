//! Region files, packed small for storage.
//!
//! Minecraft keeps a world in region files (`.mca`, and `.mcr` before 1.2):
//! up to 1024 chunks, each compressed on its own with zlib, laid out in 4 KiB
//! sectors. Compressing chunks one at a time misses what neighbouring chunks
//! share, and the sectors waste space. Like the Linear format, Baleya unpacks
//! every chunk and compresses the whole region at once with zstd, which
//! roughly halves the size.
//!
//! This is for storage only: a packed region turns back into a normal region
//! file when it is downloaded, so any server can run it. The chunks come back
//! the same, but zlib may compress them to different bytes, so the file is
//! checked by the zstd frame's own checksum, not by its hash.
//!
//! Packed layout: `BRG1`, then one zstd frame holding, for each of the 1024
//! slots: the timestamp (u32), then the compression type (u8; 0 for an empty
//! slot), then the chunk's length (u32) and bytes. zlib and gzip chunks are
//! stored unpacked; other types (LZ4, external) are kept as they were.

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::path::Path;

const MAGIC: &[u8; 4] = b"BRG1";
const SECTOR: usize = 4096;
const SLOTS: usize = 1024;
const GZIP: u8 = 1;
const ZLIB: u8 = 2;
const LEVEL: i32 = 6;

/// True for files in the region format.
pub fn is_region_path(path: &str) -> bool {
    path.ends_with(".mca") || path.ends_with(".mcr")
}

/// Packs the region file `bytes`.
pub fn pack(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.len() < 2 * SECTOR {
        bail!("too short for a region file");
    }
    let mut out = MAGIC.to_vec();
    let mut encoder = zstd::stream::Encoder::new(&mut out, LEVEL)?;
    encoder.include_checksum(true)?;
    for slot in 0..SLOTS {
        let location = &bytes[slot * 4..slot * 4 + 4];
        let timestamp = &bytes[SECTOR + slot * 4..SECTOR + slot * 4 + 4];
        encoder.write_all(timestamp)?;
        let offset = u32::from_be_bytes([0, location[0], location[1], location[2]]) as usize;
        let sectors = location[3] as usize;
        if offset < 2 || sectors == 0 {
            encoder.write_all(&[0])?;
            continue;
        }
        let start = offset * SECTOR;
        let header = bytes
            .get(start..start + 5)
            .context("a chunk points past the end of the file")?;
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = header[4];
        if length == 0 {
            encoder.write_all(&[0])?;
            continue;
        }
        let data = bytes
            .get(start + 5..start + 4 + length)
            .context("a chunk runs past the end of the file")?;
        let stored = match kind {
            ZLIB => {
                let mut plain = Vec::new();
                flate2::read::ZlibDecoder::new(data)
                    .read_to_end(&mut plain)
                    .context("a chunk is damaged")?;
                plain
            }
            GZIP => {
                let mut plain = Vec::new();
                flate2::read::GzDecoder::new(data)
                    .read_to_end(&mut plain)
                    .context("a chunk is damaged")?;
                plain
            }
            _ => data.to_vec(),
        };
        encoder.write_all(&[kind])?;
        encoder.write_all(&(stored.len() as u32).to_be_bytes())?;
        encoder.write_all(&stored)?;
    }
    encoder.finish()?;
    Ok(out)
}

/// Turns a packed region back into a region file.
pub fn unpack(packed: &[u8]) -> Result<Vec<u8>> {
    let body = packed
        .strip_prefix(MAGIC.as_slice())
        .context("not a packed region")?;
    let mut decoder = zstd::stream::Decoder::new(body)?;
    let mut header = vec![0u8; 2 * SECTOR];
    let mut chunks: Vec<u8> = Vec::new();
    let mut next_sector = 2usize;
    for slot in 0..SLOTS {
        let mut timestamp = [0u8; 4];
        decoder.read_exact(&mut timestamp)?;
        header[SECTOR + slot * 4..SECTOR + slot * 4 + 4].copy_from_slice(&timestamp);
        let mut kind = [0u8; 1];
        decoder.read_exact(&mut kind)?;
        let kind = kind[0];
        if kind == 0 {
            continue;
        }
        let mut length = [0u8; 4];
        decoder.read_exact(&mut length)?;
        let mut stored = vec![0u8; u32::from_be_bytes(length) as usize];
        decoder.read_exact(&mut stored)?;
        let data = match kind {
            ZLIB => {
                let mut e =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(&stored)?;
                e.finish()?
            }
            GZIP => {
                let mut e =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(&stored)?;
                e.finish()?
            }
            _ => stored,
        };
        let mut chunk = ((data.len() + 1) as u32).to_be_bytes().to_vec();
        chunk.push(kind);
        chunk.extend_from_slice(&data);
        let sectors = chunk.len().div_ceil(SECTOR);
        if sectors > 255 {
            bail!("a chunk is too large for a region file");
        }
        chunk.resize(sectors * SECTOR, 0);
        let offset = (next_sector as u32).to_be_bytes();
        header[slot * 4..slot * 4 + 4].copy_from_slice(&[
            offset[1],
            offset[2],
            offset[3],
            sectors as u8,
        ]);
        next_sector += sectors;
        chunks.extend_from_slice(&chunk);
    }
    // The frame's checksum is checked when the stream ends.
    let mut rest = Vec::new();
    decoder.read_to_end(&mut rest)?;
    if !rest.is_empty() {
        bail!("a packed region has extra data");
    }
    header.extend_from_slice(&chunks);
    Ok(header)
}

pub fn pack_file(from: &Path, to: &Path) -> Result<()> {
    let bytes = std::fs::read(from)?;
    std::fs::write(to, pack(&bytes)?)?;
    Ok(())
}

pub fn unpack_file(from: &Path, to: &Path) -> Result<()> {
    let bytes = std::fs::read(from)?;
    std::fs::write(to, unpack(&bytes)?)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A region file with a few chunks, written the way Minecraft does.
    pub(crate) fn sample() -> Vec<u8> {
        let mut file = vec![0u8; 2 * SECTOR];
        let mut next = 2usize;
        for (slot, size) in [(0usize, 3000usize), (5, 9000), (1023, 10)] {
            // Chunk NBT stand-in: repetitive like real chunks.
            let plain: Vec<u8> = (0..size)
                .map(|i| ((i % 7) as u8).wrapping_add(slot as u8))
                .collect();
            let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(&plain).unwrap();
            let data = e.finish().unwrap();
            let mut chunk = ((data.len() + 1) as u32).to_be_bytes().to_vec();
            chunk.push(ZLIB);
            chunk.extend_from_slice(&data);
            let sectors = chunk.len().div_ceil(SECTOR);
            chunk.resize(sectors * SECTOR, 0xAA);
            let off = (next as u32).to_be_bytes();
            file[slot * 4..slot * 4 + 4].copy_from_slice(&[off[1], off[2], off[3], sectors as u8]);
            file[SECTOR + slot * 4..SECTOR + slot * 4 + 4]
                .copy_from_slice(&(1_700_000_000u32 + slot as u32).to_be_bytes());
            file.extend_from_slice(&chunk);
            next += sectors;
        }
        file
    }

    fn chunks(file: &[u8]) -> Vec<(usize, u32, Vec<u8>)> {
        let mut found = Vec::new();
        for slot in 0..SLOTS {
            let loc = &file[slot * 4..slot * 4 + 4];
            let offset = u32::from_be_bytes([0, loc[0], loc[1], loc[2]]) as usize;
            if offset == 0 {
                continue;
            }
            let start = offset * SECTOR;
            let len = u32::from_be_bytes(file[start..start + 4].try_into().unwrap()) as usize;
            let mut plain = Vec::new();
            flate2::read::ZlibDecoder::new(&file[start + 5..start + 4 + len])
                .read_to_end(&mut plain)
                .unwrap();
            let ts = u32::from_be_bytes(
                file[SECTOR + slot * 4..SECTOR + slot * 4 + 4]
                    .try_into()
                    .unwrap(),
            );
            found.push((slot, ts, plain));
        }
        found
    }

    #[test]
    fn packs_and_unpacks_the_same_chunks() {
        let original = sample();
        let packed = pack(&original).unwrap();
        assert!(
            packed.len() < original.len() / 4,
            "{} vs {}",
            packed.len(),
            original.len()
        );
        let back = unpack(&packed).unwrap();
        assert_eq!(chunks(&back), chunks(&original));
        assert_eq!(back.len() % SECTOR, 0);
    }

    /// How much packing saves on a real world:
    /// `BALEYA_REGIONS=/path/to/world cargo test -p baleya-core --lib region::tests::measure -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a world"]
    fn measure() {
        let root = std::path::PathBuf::from(std::env::var("BALEYA_REGIONS").unwrap());
        let (mut files, mut raw, mut packed) = (0, 0u64, 0u64);
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if is_region_path(&path.to_string_lossy()) {
                    let bytes = std::fs::read(&path).unwrap();
                    let Ok(small) = pack(&bytes) else { continue };
                    assert_eq!(chunks(&unpack(&small).unwrap()), chunks(&bytes));
                    files += 1;
                    raw += bytes.len() as u64;
                    packed += small.len() as u64;
                }
            }
        }
        println!(
            "{files} region files: {:.1} MB as Minecraft keeps them, {:.1} MB packed ({:.0}%)",
            raw as f64 / 1e6,
            packed as f64 / 1e6,
            packed as f64 * 100.0 / raw as f64
        );
    }

    #[test]
    fn refuses_damage() {
        let mut packed = pack(&sample()).unwrap();
        let n = packed.len();
        packed[n / 2] ^= 0xFF;
        assert!(unpack(&packed).is_err());
        assert!(pack(b"short").is_err());
    }
}
