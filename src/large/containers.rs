//! Boundary checks for finite EBML segments and table-free RF64/BW64 WAVE files.
use super::read_at;
use crate::bytes;
use std::{
    io::{self, Read, Seek},
    sync::atomic::{AtomicBool, Ordering},
};

const MAX_EBML_HEADER: usize = 4096;

struct Element {
    id: u32,
    data: u64,
    end: u64,
}

// RFC 8794 §§4–6. Keep the marker in IDs and strip it from sizes.
fn vint(raw: &[u8], max: usize, id: bool) -> Option<(usize, u64)> {
    let first = *raw.first()?;
    let width = first.leading_zeros() as usize + 1;
    if width > max {
        return None;
    }
    let (first, rest) = raw.get(..width)?.split_first()?;
    let marker = 0x80 >> (width - 1);
    let value = if id { *first } else { *first & (marker - 1) };
    let value = rest.iter().fold(u64::from(value), |value, &byte| {
        (value << 8) | u64::from(byte)
    });
    (id || value != (1u64 << (7 * width)) - 1).then_some((width, value))
}

fn element(
    input: &mut (impl Read + Seek),
    at: u64,
    limit: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<Element>> {
    let mut header = [0; 12];
    let length = bytes::to_usize(limit.saturating_sub(at).min(header.len() as u64));
    let Some(header) = header.get_mut(..length) else {
        return Ok(None);
    };
    if !read_at(input, at, header, cancel)? {
        return Ok(None);
    }
    let Some((id_width, id)) = vint(header, 4, true) else {
        return Ok(None);
    };
    let Some((size_width, size)) = header.get(id_width..).and_then(|raw| vint(raw, 8, false))
    else {
        return Ok(None);
    };
    let Some(data) = at.checked_add((id_width + size_width) as u64) else {
        return Ok(None);
    };
    let Some(end) = data.checked_add(size).filter(|end| *end <= limit) else {
        return Ok(None);
    };
    Ok(Some(Element {
        id: u32::try_from(id).unwrap_or_default(),
        data,
        end,
    }))
}

pub(super) fn matroska(
    input: &mut (impl Read + Seek),
    start: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<(u64, &'static str)>> {
    let Some(header) = element(input, start, u64::MAX, cancel)? else {
        return Ok(None);
    };
    if header.id != 0x1a45_dfa3 || header.end - header.data > MAX_EBML_HEADER as u64 {
        return Ok(None);
    }
    let mut at = header.data;
    let mut kind = None;
    while at < header.end {
        let Some(child) = element(input, at, header.end, cancel)? else {
            return Ok(None);
        };
        if child.id == 0x4282 {
            if kind.is_some() {
                return Ok(None);
            }
            let mut name = [0; MAX_EBML_HEADER];
            let Some(name) = name.get_mut(..bytes::to_usize(child.end - child.data)) else {
                return Ok(None);
            };
            if !read_at(input, child.data, name, cancel)? {
                return Ok(None);
            }
            kind = match name.split(|&byte| byte == 0).next() {
                Some(b"matroska") => Some("mkv"),
                Some(b"webm") => Some("webm"),
                _ => return Ok(None),
            };
        }
        at = child.end;
    }
    let Some(kind) = kind else {
        return Ok(None);
    };
    let Some(segment) = element(input, at, u64::MAX, cancel)? else {
        return Ok(None);
    };
    if segment.id != 0x1853_8067 {
        return Ok(None);
    }

    // The Segment and each direct child must have finite sizes.
    // Share the element budget across all inspected levels.
    at = segment.data;
    let mut seen = 0;
    let mut budget = 1_000_000;
    while at < segment.end {
        if budget == 0 {
            return Ok(None);
        }
        budget -= 1;
        let Some(child) = element(input, at, segment.end, cancel)? else {
            return Ok(None);
        };
        let bit = match child.id {
            0x1549_a966 => 1, // Info
            0x1654_ae6b => 2, // Tracks
            0x1f43_b675 => 4, // Cluster
            _ => 0,
        };
        if bit != 0 {
            let mut nested_at = child.data;
            if nested_at == child.end {
                return Ok(None);
            }
            while nested_at < child.end {
                if budget == 0 {
                    return Ok(None);
                }
                budget -= 1;
                let Some(nested) = element(input, nested_at, child.end, cancel)? else {
                    return Ok(None);
                };
                nested_at = nested.end;
            }
            seen |= bit;
        }
        at = child.end;
    }
    Ok((seen == 7).then_some((at - start, kind)))
}

pub(super) fn wave64(
    input: &mut (impl Read + Seek),
    start: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<(u64, &'static str)>> {
    let mut header = [0; 48];
    if !read_at(input, start, &mut header, cancel)?
        || header.get(4..16) != Some(b"\xff\xff\xff\xffWAVEds64")
        || bytes::u32_le(&header, 16) != 28
        || bytes::u32_le(&header, 44) != 0
    {
        return Ok(None);
    }

    let kind = match header.get(..4) {
        Some(b"RF64") => "rf64",
        Some(b"BW64") => "bw64",
        _ => return Ok(None),
    };

    // EBU Tech 3306 and ITU-R BS.2088. ds64 replaces the RIFF and data size sentinels.
    let size = bytes::u64_le(&header, 20);
    let data_size = bytes::u64_le(&header, 28);
    let Some(end) = start.checked_add(8).and_then(|at| at.checked_add(size)) else {
        return Ok(None);
    };
    let Some(mut at) = start.checked_add(48) else {
        return Ok(None);
    };
    let mut format_seen = false;
    let mut data_seen = false;
    let mut chunk = [0; 8];
    for _ in 0..100_000 {
        if at == end {
            return Ok((format_seen && data_seen).then_some((end - start, kind)));
        }
        let Some(body) = at.checked_add(8).filter(|body| *body <= end) else {
            break;
        };
        if !read_at(input, at, &mut chunk, cancel)? {
            break;
        }
        let length = bytes::u32_le(&chunk, 4);
        let length = match (chunk.get(..4), length) {
            (Some(b"data"), u32::MAX) if format_seen && !data_seen && data_size != 0 => {
                data_seen = true;
                data_size
            }
            (Some(b"data"), _) | (_, u32::MAX) => break,
            (Some(b"fmt "), length) if length >= 16 && !format_seen => {
                format_seen = true;
                u64::from(length)
            }
            (Some(b"fmt "), _) => break,
            (_, length) => u64::from(length),
        };
        let Some(next) = length
            .checked_next_multiple_of(2)
            .and_then(|padded| body.checked_add(padded))
        else {
            break;
        };
        at = next;
    }
    Ok(None)
}

pub(crate) const MAX_FTYP: usize = 4096;

struct Mp4Box {
    kind: [u8; 4],
    data: u64,
    end: u64,
}

fn mp4_box(
    input: &mut (impl Read + Seek),
    at: u64,
    limit: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<Mp4Box>> {
    if limit.saturating_sub(at) < 8 {
        return Ok(None);
    }
    let mut header = [0; 8];
    if !read_at(input, at, &mut header, cancel)? {
        return Ok(None);
    }
    let raw_size = bytes::u32_be(&header, 0);
    let Some(kind): Option<[u8; 4]> = header.get(4..8).and_then(|slice| slice.try_into().ok())
    else {
        return Ok(None);
    };
    let (mut header_len, total_size) = match raw_size {
        0 | 2..=7 => return Ok(None),
        1 => {
            if limit.saturating_sub(at) < 16 {
                return Ok(None);
            }
            let Some(ext_at) = at.checked_add(8) else {
                return Ok(None);
            };
            let mut ext = [0; 8];
            if !read_at(input, ext_at, &mut ext, cancel)? {
                return Ok(None);
            }
            let large = bytes::u64_be(&ext, 0);
            if large < 16 {
                return Ok(None);
            }
            (16u64, large)
        }
        size => (8u64, u64::from(size)),
    };
    if &kind == b"uuid" {
        let Some(with_uuid) = header_len.checked_add(16) else {
            return Ok(None);
        };
        if total_size < with_uuid {
            return Ok(None);
        }
        header_len = with_uuid;
    }
    let Some(data) = at.checked_add(header_len) else {
        return Ok(None);
    };
    let Some(end) = at.checked_add(total_size).filter(|end| *end <= limit) else {
        return Ok(None);
    };
    Ok(Some(Mp4Box { kind, data, end }))
}

pub(crate) fn is_mp4_brand(ftyp_payload: &[u8]) -> bool {
    if ftyp_payload.len() < 8 || !ftyp_payload.len().is_multiple_of(4) {
        return false;
    }
    let Some(major) = ftyp_payload.get(..4) else {
        return false;
    };
    if !major.iter().all(|&byte| (0x20..=0x7e).contains(&byte)) {
        return false;
    }
    if matches!(
        major,
        b"isom"
            | b"iso2"
            | b"iso3"
            | b"iso4"
            | b"iso5"
            | b"iso6"
            | b"mp41"
            | b"mp42"
            | b"avc1"
            | b"M4V "
            | b"dash"
            | b"msdh"
            | b"msix"
            | b"f4v "
            | b"mp71"
            | b"mmp4"
            | b"MSNV"
            | b"XAVC"
    ) {
        return true;
    }
    // Exclude distinct ISO BMFF formats (QuickTime, M4A audio, HEIF/AVIF, 3GP, JP2).
    if matches!(
        major,
        b"qt  "
            | b"M4A "
            | b"M4B "
            | b"M4P "
            | b"heic"
            | b"heix"
            | b"hevc"
            | b"hevx"
            | b"heim"
            | b"heis"
            | b"hevm"
            | b"hevs"
            | b"mif1"
            | b"msf1"
            | b"avif"
            | b"avis"
            | b"3gp4"
            | b"3gp5"
            | b"3gp6"
            | b"3gp7"
            | b"3gp8"
            | b"3gp9"
            | b"3g2a"
            | b"3g2b"
            | b"3g2c"
            | b"jp2 "
            | b"jpx "
            | b"jpm "
            | b"crx "
    ) {
        return false;
    }
    // Vendor-branded MP4s (e.g. camera recorders) list a standard MP4 brand as compatible.
    ftyp_payload.get(8..).is_some_and(|rest| {
        rest.as_chunks::<4>().0.iter().any(|brand| {
            matches!(
                brand,
                b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"M4V "
            )
        })
    })
}

fn is_top_level_mp4_box(kind: &[u8]) -> bool {
    matches!(
        kind,
        b"moov"
            | b"mdat"
            | b"free"
            | b"skip"
            | b"wide"
            | b"meta"
            | b"udta"
            | b"pdin"
            | b"uuid"
            | b"meco"
            | b"bloc"
            | b"styp"
            | b"sidx"
            | b"ssix"
            | b"prft"
            | b"moof"
            | b"mfra"
            | b"emsg"
    )
}

const MAX_UNKNOWN_MP4_BOXES: usize = 8;

fn is_mp4_box_type(kind: &[u8]) -> bool {
    kind.len() == 4
        && kind != b"ftyp"
        && kind.iter().all(|&byte| (0x20..=0x7e).contains(&byte))
}

fn in_mdat_payload(mdat_payloads: &[(u64, u64)], offset: u64) -> bool {
    let idx = mdat_payloads.partition_point(|&(start, _)| start <= offset);
    idx.checked_sub(1)
        .and_then(|i| mdat_payloads.get(i))
        .is_some_and(|&(_, end)| offset < end)
}

struct Mp4Walker<'a, R> {
    input: &'a mut R,
    cancel: &'a AtomicBool,
    budget: usize,
    chunk_tables: Vec<(u64, u64, u64)>,
}

impl<R: Read + Seek> Mp4Walker<'_, R> {
    fn step(&mut self) -> bool {
        if self.budget == 0 || self.cancel.load(Ordering::Relaxed) {
            return false;
        }
        self.budget -= 1;
        true
    }

    fn validate_chunk_offsets(&mut self, mdat_payloads: &[(u64, u64)]) -> io::Result<bool> {
        let mut block = [0u8; 4096];
        for idx in 0..self.chunk_tables.len() {
            let Some(&(start_at, end_at, entry_width)) = self.chunk_tables.get(idx) else {
                return Ok(false);
            };
            let mut cursor = start_at;
            while cursor < end_at {
                if !self.step() {
                    return Ok(false);
                }
                let remaining = end_at - cursor;
                let to_read = bytes::to_usize(remaining.min(block.len() as u64));
                let Some(slice) = block.get_mut(..to_read) else {
                    return Ok(false);
                };
                if !read_at(self.input, cursor, slice, self.cancel)? {
                    return Ok(false);
                }
                if entry_width == 4 {
                    let (chunks, rem) = slice.as_chunks::<4>();
                    if !rem.is_empty() {
                        return Ok(false);
                    }
                    for raw in chunks {
                        let offset = u64::from(u32::from_be_bytes(*raw));
                        if !in_mdat_payload(mdat_payloads, offset) {
                            return Ok(false);
                        }
                    }
                } else {
                    let (chunks, rem) = slice.as_chunks::<8>();
                    if !rem.is_empty() {
                        return Ok(false);
                    }
                    for raw in chunks {
                        let offset = u64::from_be_bytes(*raw);
                        if !in_mdat_payload(mdat_payloads, offset) {
                            return Ok(false);
                        }
                    }
                }
                cursor += to_read as u64;
            }
        }
        Ok(true)
    }

    fn fullbox_version(&mut self, at: u64) -> io::Result<Option<u8>> {
        let mut version = [0; 1];
        if !read_at(self.input, at, &mut version, self.cancel)? {
            return Ok(None);
        }
        Ok(version.first().copied())
    }

    fn validate_stsd(&mut self, data: u64, end: u64) -> io::Result<Option<u64>> {
        let payload = end - data;
        if payload < 8 {
            return Ok(None);
        }
        let mut head = [0; 8];
        if !read_at(self.input, data, &mut head, self.cancel)? {
            return Ok(None);
        }
        let version_and_flags = bytes::u32_be(&head, 0);
        let version = version_and_flags >> 24;
        let flags = version_and_flags & 0x00ff_ffff;
        let entry_count = u64::from(bytes::u32_be(&head, 4));
        if !matches!(version, 0 | 1)
            || flags != 0
            || entry_count
                .checked_mul(16)
                .and_then(|bytes_len| bytes_len.checked_add(8))
                .is_none_or(|min_payload| payload < min_payload)
        {
            return Ok(None);
        }
        let Some(mut cursor) = data.checked_add(8) else {
            return Ok(None);
        };
        for _ in 0..entry_count {
            if !self.step() || cursor >= end {
                return Ok(None);
            }
            let Some(entry) = mp4_box(self.input, cursor, end, self.cancel)? else {
                return Ok(None);
            };
            if !is_mp4_box_type(&entry.kind) || entry.end - entry.data < 8 {
                return Ok(None);
            }
            cursor = entry.end;
        }
        Ok((cursor == end).then_some(entry_count))
    }

    fn validate_stbl(&mut self, data: u64, end: u64) -> io::Result<bool> {
        let mut at = data;
        let mut stsd_entries = None;
        let mut chunk_table_seen = false;
        let mut has_media_chunks = false;
        while at < end {
            if !self.step() {
                return Ok(false);
            }
            let Some(child) = mp4_box(self.input, at, end, self.cancel)? else {
                return Ok(false);
            };
            let payload = child.end - child.data;
            match &child.kind {
                b"stsd" => {
                    if stsd_entries.is_some() {
                        return Ok(false);
                    }
                    let Some(entries) = self.validate_stsd(child.data, child.end)? else {
                        return Ok(false);
                    };
                    stsd_entries = Some(entries);
                }
                b"stco" | b"co64" => {
                    if chunk_table_seen {
                        return Ok(false);
                    }
                    let entry_width: u64 = if &child.kind == b"stco" { 4 } else { 8 };
                    let mut head = [0; 8];
                    if payload < 8 || !read_at(self.input, child.data, &mut head, self.cancel)? {
                        return Ok(false);
                    }
                    let version = head.first().copied().unwrap_or(u8::MAX);
                    let count = u64::from(bytes::u32_be(&head, 4));
                    if version != 0
                        || count
                            .checked_mul(entry_width)
                            .and_then(|bytes_len| bytes_len.checked_add(8))
                            != Some(payload)
                    {
                        return Ok(false);
                    }
                    if count > 0 {
                        has_media_chunks = true;
                        let Some(entries_start) = child.data.checked_add(8) else {
                            return Ok(false);
                        };
                        self.chunk_tables
                            .push((entries_start, child.end, entry_width));
                    }
                    chunk_table_seen = true;
                }
                _ => {}
            }
            at = child.end;
        }
        let Some(entry_count) = stsd_entries else {
            return Ok(false);
        };
        if has_media_chunks && entry_count == 0 {
            return Ok(false);
        }
        Ok(at == end && chunk_table_seen)
    }

    fn validate_minf(&mut self, data: u64, end: u64) -> io::Result<bool> {
        let mut at = data;
        let mut stbl_seen = false;
        while at < end {
            if !self.step() {
                return Ok(false);
            }
            let Some(child) = mp4_box(self.input, at, end, self.cancel)? else {
                return Ok(false);
            };
            if &child.kind == b"stbl" {
                if stbl_seen || !self.validate_stbl(child.data, child.end)? {
                    return Ok(false);
                }
                stbl_seen = true;
            }
            at = child.end;
        }
        Ok(at == end && stbl_seen)
    }

    fn validate_mdia(&mut self, data: u64, end: u64) -> io::Result<bool> {
        let mut at = data;
        let mut mdhd_seen = false;
        let mut hdlr_seen = false;
        let mut minf_seen = false;
        while at < end {
            if !self.step() {
                return Ok(false);
            }
            let Some(child) = mp4_box(self.input, at, end, self.cancel)? else {
                return Ok(false);
            };
            let payload = child.end - child.data;
            match &child.kind {
                b"mdhd" => {
                    let Some(version) = self.fullbox_version(child.data)? else {
                        return Ok(false);
                    };
                    if mdhd_seen || !matches!((version, payload), (0, 24) | (1, 36)) {
                        return Ok(false);
                    }
                    mdhd_seen = true;
                }
                b"hdlr" => {
                    let Some(version) = self.fullbox_version(child.data)? else {
                        return Ok(false);
                    };
                    if hdlr_seen || version != 0 || payload < 24 {
                        return Ok(false);
                    }
                    hdlr_seen = true;
                }
                b"minf" => {
                    if minf_seen || !self.validate_minf(child.data, child.end)? {
                        return Ok(false);
                    }
                    minf_seen = true;
                }
                _ => {}
            }
            at = child.end;
        }
        Ok(at == end && mdhd_seen && hdlr_seen && minf_seen)
    }

    fn validate_trak(&mut self, data: u64, end: u64) -> io::Result<bool> {
        let mut at = data;
        let mut tkhd_seen = false;
        let mut mdia_seen = false;
        while at < end {
            if !self.step() {
                return Ok(false);
            }
            let Some(child) = mp4_box(self.input, at, end, self.cancel)? else {
                return Ok(false);
            };
            let payload = child.end - child.data;
            match &child.kind {
                b"tkhd" => {
                    let Some(version) = self.fullbox_version(child.data)? else {
                        return Ok(false);
                    };
                    if tkhd_seen || !matches!((version, payload), (0, 84) | (1, 96)) {
                        return Ok(false);
                    }
                    tkhd_seen = true;
                }
                b"mdia" => {
                    if mdia_seen || !self.validate_mdia(child.data, child.end)? {
                        return Ok(false);
                    }
                    mdia_seen = true;
                }
                _ => {}
            }
            at = child.end;
        }
        Ok(at == end && tkhd_seen && mdia_seen)
    }

    fn validate_moov(&mut self, data: u64, end: u64) -> io::Result<bool> {
        let mut at = data;
        let mut mvhd_seen = false;
        let mut trak_seen = false;
        while at < end {
            if !self.step() {
                return Ok(false);
            }
            let Some(child) = mp4_box(self.input, at, end, self.cancel)? else {
                return Ok(false);
            };
            let payload = child.end - child.data;
            match &child.kind {
                b"mvhd" => {
                    let Some(version) = self.fullbox_version(child.data)? else {
                        return Ok(false);
                    };
                    if mvhd_seen || !matches!((version, payload), (0, 100) | (1, 112)) {
                        return Ok(false);
                    }
                    mvhd_seen = true;
                }
                b"trak" => {
                    if !self.validate_trak(child.data, child.end)? {
                        return Ok(false);
                    }
                    trak_seen = true;
                }
                _ => {}
            }
            at = child.end;
        }
        Ok(at == end && mvhd_seen && trak_seen)
    }

    fn validate_tfhd(&mut self, data: u64, payload: u64) -> io::Result<bool> {
        if payload < 8 {
            return Ok(false);
        }
        let mut head = [0; 4];
        if !read_at(self.input, data, &mut head, self.cancel)? {
            return Ok(false);
        }
        let version_and_flags = bytes::u32_be(&head, 0);
        let version = version_and_flags >> 24;
        let flags = version_and_flags & 0x00ff_ffff;
        if version != 0 || (flags & !0x03_003b) != 0 {
            return Ok(false);
        }
        let mut expected = 8u64;
        if (flags & 0x00_0001) != 0 {
            expected += 8;
        }
        if (flags & 0x00_0002) != 0 {
            expected += 4;
        }
        if (flags & 0x00_0008) != 0 {
            expected += 4;
        }
        if (flags & 0x00_0010) != 0 {
            expected += 4;
        }
        if (flags & 0x00_0020) != 0 {
            expected += 4;
        }
        Ok(payload == expected)
    }

    fn validate_traf(&mut self, data: u64, end: u64) -> io::Result<bool> {
        let mut at = data;
        let mut tfhd_seen = false;
        while at < end {
            if !self.step() {
                return Ok(false);
            }
            let Some(child) = mp4_box(self.input, at, end, self.cancel)? else {
                return Ok(false);
            };
            if &child.kind == b"tfhd" {
                let payload = child.end - child.data;
                if tfhd_seen || !self.validate_tfhd(child.data, payload)? {
                    return Ok(false);
                }
                tfhd_seen = true;
            }
            at = child.end;
        }
        Ok(at == end && tfhd_seen)
    }

    fn validate_moof(&mut self, data: u64, end: u64) -> io::Result<bool> {
        let mut at = data;
        let mut mfhd_seen = false;
        while at < end {
            if !self.step() {
                return Ok(false);
            }
            let Some(child) = mp4_box(self.input, at, end, self.cancel)? else {
                return Ok(false);
            };
            match &child.kind {
                b"mfhd" => {
                    let Some(version) = self.fullbox_version(child.data)? else {
                        return Ok(false);
                    };
                    if mfhd_seen || version != 0 || child.end - child.data != 8 {
                        return Ok(false);
                    }
                    mfhd_seen = true;
                }
                b"traf" => {
                    if !self.validate_traf(child.data, child.end)? {
                        return Ok(false);
                    }
                }
                _ => {}
            }
            at = child.end;
        }
        Ok(at == end && mfhd_seen)
    }

    fn has_valid_continuation(&mut self, start_at: u64) -> io::Result<Option<bool>> {
        let mut cursor = start_at;
        let mut peek = [0; 8];
        for unknown_seen in 0..=MAX_UNKNOWN_MP4_BOXES {
            if !self.step() {
                return Ok(None);
            }
            if !read_at(self.input, cursor, &mut peek, self.cancel)? {
                return Ok(Some(false));
            }
            let Some(kind) = peek.get(4..8) else {
                return Ok(Some(false));
            };
            if is_top_level_mp4_box(kind) {
                let Some(next) = mp4_box(self.input, cursor, u64::MAX, self.cancel)? else {
                    return Ok(Some(false));
                };
                let Some(last) = next.end.checked_sub(1) else {
                    return Ok(Some(false));
                };
                return Ok(Some(read_at(self.input, last, &mut [0], self.cancel)?));
            }
            if unknown_seen == MAX_UNKNOWN_MP4_BOXES || !is_mp4_box_type(kind) {
                return Ok(Some(false));
            }
            let Some(unknown) = mp4_box(self.input, cursor, u64::MAX, self.cancel)? else {
                return Ok(Some(false));
            };
            let Some(last) = unknown.end.checked_sub(1) else {
                return Ok(Some(false));
            };
            if !read_at(self.input, last, &mut [0], self.cancel)? {
                return Ok(Some(false));
            }
            cursor = unknown.end;
        }
        Ok(Some(false))
    }
}

pub(super) fn mp4(
    input: &mut (impl Read + Seek),
    start: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<u64>> {
    let Some(ftyp) = mp4_box(input, start, u64::MAX, cancel)? else {
        return Ok(None);
    };
    let ftyp_len = ftyp.end - ftyp.data;
    if &ftyp.kind != b"ftyp" || ftyp_len > MAX_FTYP as u64 {
        return Ok(None);
    }
    let mut brand_buf = [0; MAX_FTYP];
    let Some(payload) = brand_buf.get_mut(..bytes::to_usize(ftyp_len)) else {
        return Ok(None);
    };
    if !read_at(input, ftyp.data, payload, cancel)? || !is_mp4_brand(payload) {
        return Ok(None);
    }

    let mut at = ftyp.end;
    let mut moov_seen = false;
    let mut mdat_payloads: Vec<(u64, u64)> = Vec::new();
    let mut walker = Mp4Walker {
        input,
        cancel,
        budget: 100_000,
        chunk_tables: Vec::new(),
    };
    let mut peek = [0; 8];

    loop {
        if !read_at(walker.input, at, &mut peek, walker.cancel)? {
            if walker.cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            break;
        }
        let Some(kind) = peek.get(4..8) else {
            break;
        };
        if !is_top_level_mp4_box(kind) {
            let Some(continues) = walker.has_valid_continuation(at)? else {
                return Ok(None);
            };
            if !continues {
                break;
            }
        }
        if !walker.step() {
            return Ok(None);
        }
        let Some(top) = mp4_box(walker.input, at, u64::MAX, walker.cancel)? else {
            return Ok(None);
        };
        let Some(last) = top.end.checked_sub(1) else {
            return Ok(None);
        };
        if !read_at(walker.input, last, &mut [0], walker.cancel)? {
            return Ok(None);
        }
        match &top.kind {
            b"moov" => {
                if moov_seen || !walker.validate_moov(top.data, top.end)? {
                    return Ok(None);
                }
                moov_seen = true;
            }
            b"mdat" => {
                if top.end > top.data {
                    mdat_payloads.push((top.data - start, top.end - start));
                }
            }
            b"moof" if !walker.validate_moof(top.data, top.end)? => {
                return Ok(None);
            }
            _ => {}
        }
        at = top.end;
    }

    if !moov_seen || mdat_payloads.is_empty() {
        return Ok(None);
    }
    if !walker.validate_chunk_offsets(&mdat_payloads)? {
        return Ok(None);
    }
    Ok(Some(at - start))
}
