//! Boundary check for MP4 files, from their top-level ISO base media boxes.
use super::read_at;
use crate::bytes;
use std::{
    io::{self, Read, Seek},
    sync::atomic::AtomicBool,
};

const fn tag(name: [u8; 4]) -> u32 {
    u32::from_be_bytes(name)
}

const FTYP: u32 = tag(*b"ftyp");
const MOOV: u32 = tag(*b"moov");
const MDAT: u32 = tag(*b"mdat");
const MVHD: u32 = tag(*b"mvhd");
const TRAK: u32 = tag(*b"trak");
/// Top-level boxes that may sit between `ftyp` and the end of the file.
const CHAIN: [u32; 9] = [
    MOOV,
    MDAT,
    tag(*b"moof"),
    tag(*b"mfra"),
    tag(*b"sidx"),
    tag(*b"free"),
    tag(*b"skip"),
    tag(*b"wide"),
    tag(*b"pdin"),
];
/// Largest `ftyp` box: major brand, minor version and compatible brands.
const MAX_FTYP: u64 = 256;
/// Boxes inspected per file. A longer chain is rejected, never cut short.
const MAX_BOXES: u32 = 1_000_000;

/// Major brands that plain MP4 muxers write. Apple movie, HEIF, M4A and 3GPP
/// brands name other formats and are not carved as MP4.
pub(crate) fn is_mp4_brand(brand: &[u8]) -> bool {
    matches!(
        brand,
        b"isom" | b"iso2" | b"iso4" | b"iso5" | b"iso6" | b"mp41" | b"mp42" | b"avc1" | b"dash"
    )
}

/// Whether `head` opens with an `ftyp` box, in its compact or 64-bit header
/// form, whose major brand is an MP4 one.
pub(crate) fn is_mp4_head(head: &[u8]) -> bool {
    let brand = if head.starts_with(&[0, 0, 0, 1]) {
        16..20
    } else {
        8..12
    };
    head.get(4..8) == Some(b"ftyp".as_slice()) && head.get(brand).is_some_and(is_mp4_brand)
}

struct BoxHeader {
    kind: u32,
    /// Bytes taken by the size and type fields.
    header: u64,
    /// Total box size, header included. 0 when the box runs to the end of the
    /// file or its extended size is cut off.
    size: u64,
}

fn header(
    input: &mut (impl Read + Seek),
    at: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<BoxHeader>> {
    let mut raw = [0; 8];
    if !read_at(input, at, &mut raw, cancel)? {
        return Ok(None);
    }
    let kind = bytes::u32_be(&raw, 4);
    let (header, size) = match bytes::u32_be(&raw, 0) {
        0 => (8, 0),
        1 => {
            let mut large = [0; 8];
            let complete = match at.checked_add(8) {
                Some(next) => read_at(input, next, &mut large, cancel)?,
                None => false,
            };
            // A cut-off extended size counts as unknown, like size 0.
            (
                16,
                if complete {
                    bytes::u64_be(&large, 0)
                } else {
                    0
                },
            )
        }
        size => (8, u64::from(size)),
    };
    Ok((size == 0 || size >= header).then_some(BoxHeader { kind, header, size }))
}

/// A `moov` box spanning `children..end` must hold a movie header and a track.
fn movie_is_valid(
    input: &mut (impl Read + Seek),
    children: u64,
    end: u64,
    cancel: &AtomicBool,
) -> io::Result<bool> {
    let mut child_at = children;
    let (mut header_seen, mut track_seen) = (false, false);
    for _ in 0..MAX_BOXES {
        if child_at == end {
            return Ok(header_seen && track_seen);
        }
        let Some(child) = header(input, child_at, cancel)?.filter(|child| child.size != 0) else {
            return Ok(false);
        };
        match child.kind {
            MVHD => header_seen = true,
            TRAK => track_seen = true,
            _ => {}
        }
        match child_at.checked_add(child.size) {
            Some(next) if next <= end => child_at = next,
            _ => return Ok(false),
        }
    }
    Ok(false)
}

/// Size of the MP4 file starting at `start`: an `ftyp` box with an MP4 brand,
/// then known top-level boxes up to the first other box or the end of the
/// source, including a movie box and media data.
pub(super) fn boundary(
    input: &mut (impl Read + Seek),
    start: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<u64>> {
    let Some(ftyp) = header(input, start, cancel)? else {
        return Ok(None);
    };
    let mut brand = [0; 4];
    if ftyp.kind != FTYP
        || !(ftyp.header + 8..=MAX_FTYP).contains(&ftyp.size)
        || !read_at(input, start + ftyp.header, &mut brand, cancel)?
        || !is_mp4_brand(&brand)
    {
        return Ok(None);
    }
    let Some(mut at) = start.checked_add(ftyp.size) else {
        return Ok(None);
    };
    let (mut movie, mut media) = (false, false);
    for _ in 0..MAX_BOXES {
        let item = header(input, at, cancel)?.filter(|item| CHAIN.contains(&item.kind));
        let Some(item) = item else {
            return Ok((movie && media).then_some(at - start));
        };
        // A chain box that runs to the end of the file would be cut off.
        if item.size == 0 {
            return Ok(None);
        }
        let Some(next) = at.checked_add(item.size) else {
            return Ok(None);
        };
        match item.kind {
            MOOV if movie => return Ok(None),
            MOOV => {
                if !movie_is_valid(input, at + item.header, next, cancel)? {
                    return Ok(None);
                }
                movie = true;
            }
            MDAT => media = true,
            _ => {}
        }
        at = next;
    }
    Ok(None)
}
