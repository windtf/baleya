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
//!
//! **Patches.** A server rewrites only the chunks near players, yet any
//! change makes a new region file. So when a region changes, Baleya can
//! upload just the chunks that differ: a patch. Most of a rewritten chunk is
//! as it was (the server bumps counters such as how long players spent in
//! it), so each chunk is compressed with its last version as the zstd
//! dictionary, which costs only what changed. Both sides have that last
//! version: the uploader keeps a copy of what it last synced, and a reader
//! applies patches in order. Patch layout: `BRP2`, then for each changed
//! slot: its number (u16), timestamp (u32) and compression type (u8), and
//! unless the slot is now empty, how the chunk is stored (u8: 0 alone, 1
//! against its last version), its length (u32) and its zstd frame. The
//! number `0xFFFF` ends the patch.

use anyhow::{Context, Result, bail};
use std::io::{Read, Write};

const MAGIC: &[u8; 4] = b"BRG1";
const PATCH_MAGIC: &[u8; 4] = b"BRP2";
const ALONE: u8 = 0;
const AGAINST_LAST: u8 = 1;
const SECTOR: usize = 4096;
const SLOTS: usize = 1024;
const END: u16 = 0xFFFF;
const GZIP: u8 = 1;
const ZLIB: u8 = 2;
const LEVEL: i32 = 6;

/// True for files in the region format.
pub fn is_region_path(path: &str) -> bool {
    path.ends_with(".mca") || path.ends_with(".mcr")
}

/// One chunk's place in a region.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Slot {
    timestamp: [u8; 4],
    /// The compression type; 0 for an empty slot.
    kind: u8,
    /// The chunk, unpacked if it was zlib or gzip.
    data: Vec<u8>,
}

/// A region file's chunks, unpacked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    slots: Vec<Slot>,
}

impl Region {
    /// Reads a region file.
    pub fn read(bytes: &[u8]) -> Result<Region> {
        if bytes.len() < 2 * SECTOR {
            bail!("too short for a region file");
        }
        let mut slots = Vec::with_capacity(SLOTS);
        for slot in 0..SLOTS {
            let location = &bytes[slot * 4..slot * 4 + 4];
            let mut timestamp = [0u8; 4];
            timestamp.copy_from_slice(&bytes[SECTOR + slot * 4..SECTOR + slot * 4 + 4]);
            let offset = u32::from_be_bytes([0, location[0], location[1], location[2]]) as usize;
            let sectors = location[3] as usize;
            let empty = Slot {
                timestamp,
                ..Slot::default()
            };
            if offset < 2 || sectors == 0 {
                slots.push(empty);
                continue;
            }
            let start = offset * SECTOR;
            let header = bytes
                .get(start..start + 5)
                .context("a chunk points past the end of the file")?;
            let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
            let kind = header[4];
            if length == 0 || kind == 0 {
                slots.push(empty);
                continue;
            }
            let data = bytes
                .get(start + 5..start + 4 + length)
                .context("a chunk runs past the end of the file")?;
            let data = match kind {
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
            slots.push(Slot {
                timestamp,
                kind,
                data,
            });
        }
        Ok(Region { slots })
    }

    /// Writes the region file Minecraft reads.
    pub fn write(&self) -> Result<Vec<u8>> {
        let mut header = vec![0u8; 2 * SECTOR];
        let mut chunks: Vec<u8> = Vec::new();
        let mut next_sector = 2usize;
        for (index, slot) in self.slots.iter().enumerate() {
            header[SECTOR + index * 4..SECTOR + index * 4 + 4].copy_from_slice(&slot.timestamp);
            if slot.kind == 0 {
                continue;
            }
            let data = match slot.kind {
                ZLIB => {
                    let mut e =
                        flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                    e.write_all(&slot.data)?;
                    e.finish()?
                }
                GZIP => {
                    let mut e =
                        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                    e.write_all(&slot.data)?;
                    e.finish()?
                }
                _ => slot.data.clone(),
            };
            let mut chunk = ((data.len() + 1) as u32).to_be_bytes().to_vec();
            chunk.push(slot.kind);
            chunk.extend_from_slice(&data);
            let sectors = chunk.len().div_ceil(SECTOR);
            if sectors > 255 {
                bail!("a chunk is too large for a region file");
            }
            chunk.resize(sectors * SECTOR, 0);
            let offset = (next_sector as u32).to_be_bytes();
            header[index * 4..index * 4 + 4].copy_from_slice(&[
                offset[1],
                offset[2],
                offset[3],
                sectors as u8,
            ]);
            next_sector += sectors;
            chunks.extend_from_slice(&chunk);
        }
        header.extend_from_slice(&chunks);
        Ok(header)
    }

    /// The whole region, packed small.
    pub fn pack(&self) -> Result<Vec<u8>> {
        let mut out = MAGIC.to_vec();
        let mut encoder = zstd::stream::Encoder::new(&mut out, LEVEL)?;
        encoder.include_checksum(true)?;
        for slot in &self.slots {
            write_slot(&mut encoder, slot)?;
        }
        encoder.finish()?;
        Ok(out)
    }

    /// Reads a packed region.
    pub fn unpack(packed: &[u8]) -> Result<Region> {
        let body = packed
            .strip_prefix(MAGIC.as_slice())
            .context("not a packed region")?;
        let mut decoder = zstd::stream::Decoder::new(body)?;
        let mut slots = Vec::with_capacity(SLOTS);
        for _ in 0..SLOTS {
            slots.push(read_slot(&mut decoder)?);
        }
        finish(decoder)?;
        Ok(Region { slots })
    }

    /// The chunks that differ from `old`, as a patch, and how many there are.
    pub fn patch_from(&self, old: &Region) -> Result<(Vec<u8>, usize)> {
        let mut out = PATCH_MAGIC.to_vec();
        let mut changed = 0;
        for (index, (new, old)) in self.slots.iter().zip(&old.slots).enumerate() {
            if new == old {
                continue;
            }
            changed += 1;
            out.extend_from_slice(&(index as u16).to_be_bytes());
            out.extend_from_slice(&new.timestamp);
            out.push(new.kind);
            if new.kind == 0 {
                continue;
            }
            let (how, dictionary): (u8, &[u8]) = if old.kind == new.kind && !old.data.is_empty() {
                (AGAINST_LAST, &old.data)
            } else {
                (ALONE, &[])
            };
            let mut encoder =
                zstd::stream::Encoder::with_dictionary(Vec::new(), LEVEL, dictionary)?;
            encoder.include_checksum(true)?;
            encoder.write_all(&new.data)?;
            let frame = encoder.finish()?;
            out.push(how);
            out.extend_from_slice(&(frame.len() as u32).to_be_bytes());
            out.extend_from_slice(&frame);
        }
        out.extend_from_slice(&END.to_be_bytes());
        Ok((out, changed))
    }

    /// Applies a patch made by [`Region::patch_from`] against this region.
    pub fn apply(&mut self, patch: &[u8]) -> Result<()> {
        let mut input = patch
            .strip_prefix(PATCH_MAGIC.as_slice())
            .context("not a region patch")?;
        loop {
            let mut index = [0u8; 2];
            input.read_exact(&mut index)?;
            let index = u16::from_be_bytes(index);
            if index == END {
                break;
            }
            let slot = self
                .slots
                .get_mut(index as usize)
                .context("a patch names a slot that does not exist")?;
            let mut timestamp = [0u8; 4];
            input.read_exact(&mut timestamp)?;
            let mut kind = [0u8; 1];
            input.read_exact(&mut kind)?;
            let kind = kind[0];
            if kind == 0 {
                *slot = Slot {
                    timestamp,
                    ..Slot::default()
                };
                continue;
            }
            let mut head = [0u8; 5];
            input.read_exact(&mut head)?;
            let length = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
            let frame = input
                .get(..length)
                .context("a patch ends in the middle of a chunk")?;
            input = &input[length..];
            let dictionary: &[u8] = match head[0] {
                ALONE => &[],
                AGAINST_LAST => &slot.data,
                other => bail!("a patch stores a chunk in an unknown way ({other})"),
            };
            let mut data = Vec::new();
            zstd::stream::Decoder::with_dictionary(frame, dictionary)?
                .read_to_end(&mut data)
                .context("a chunk in a patch is damaged")?;
            *slot = Slot {
                timestamp,
                kind,
                data,
            };
        }
        if !input.is_empty() {
            bail!("extra data after a patch");
        }
        Ok(())
    }
}

fn write_slot(out: &mut impl Write, slot: &Slot) -> Result<()> {
    out.write_all(&slot.timestamp)?;
    out.write_all(&[slot.kind])?;
    if slot.kind != 0 {
        out.write_all(&(slot.data.len() as u32).to_be_bytes())?;
        out.write_all(&slot.data)?;
    }
    Ok(())
}

fn read_slot(input: &mut impl Read) -> Result<Slot> {
    let mut timestamp = [0u8; 4];
    input.read_exact(&mut timestamp)?;
    let mut kind = [0u8; 1];
    input.read_exact(&mut kind)?;
    let kind = kind[0];
    if kind == 0 {
        return Ok(Slot {
            timestamp,
            ..Slot::default()
        });
    }
    let mut length = [0u8; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > 255 * SECTOR * 64 {
        bail!("a chunk claims to be {length} bytes");
    }
    let mut data = vec![0u8; length];
    input.read_exact(&mut data)?;
    Ok(Slot {
        timestamp,
        kind,
        data,
    })
}

/// Reads to the end of a zstd frame, which checks its checksum.
fn finish(mut decoder: impl Read) -> Result<()> {
    let mut rest = Vec::new();
    decoder.read_to_end(&mut rest)?;
    if !rest.is_empty() {
        bail!("extra data after the chunks");
    }
    Ok(())
}

/// Packs the region file `bytes`.
pub fn pack(bytes: &[u8]) -> Result<Vec<u8>> {
    Region::read(bytes)?.pack()
}

/// Turns a packed region back into a region file.
pub fn unpack(packed: &[u8]) -> Result<Vec<u8>> {
    Region::unpack(packed)?.write()
}
