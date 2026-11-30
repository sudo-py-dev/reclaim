use reclaim::{Event, ScanMedia, Validation, recover_reader, scan_reader, scan_reader_filtered};
use std::{
    io::{Seek, SeekFrom, Write},
    sync::atomic::AtomicBool,
};

#[test]
fn large_wav_is_exported_and_truncated_or_changed_candidates_are_rejected() {
    let mut disk = tempfile::tempfile().unwrap();
    let payload = 65 * 1024 * 1024u32;
    let size = u64::from(payload) + 44;
    let offset = 512;
    disk.seek(SeekFrom::Start(offset)).unwrap();
    let mut header = Vec::new();
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(payload + 36).to_le_bytes());
    header.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    header.extend_from_slice(&8000u32.to_le_bytes());
    header.extend_from_slice(&8000u32.to_le_bytes());
    header.extend_from_slice(b"\x01\0\x08\0data");
    header.extend_from_slice(&payload.to_le_bytes());
    disk.write_all(&header).unwrap();

    let scan = |disk: &mut std::fs::File| {
        let mut results = Vec::new();
        scan_reader(disk, &AtomicBool::new(false), |event| {
            if let Event::Found(file) = event
                && file.kind == "wav"
            {
                results.push(file);
            }
        })
        .unwrap();
        results
    };
    disk.set_len(offset + size - 1).unwrap();
    assert!(scan(&mut disk).is_empty());
    disk.set_len(offset + size).unwrap();
    let files = scan(&mut disk);
    assert_eq!(files.len(), 1);
    let found = &files[0];
    assert_eq!(
        (found.offset, found.size, found.validation),
        (offset, size, Validation::Unverified)
    );

    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("audio.wav");
    recover_reader(&mut disk, &output, found).unwrap();
    assert_eq!(std::fs::metadata(output).unwrap().len(), size);

    disk.seek(SeekFrom::Start(offset + 4)).unwrap();
    disk.write_all(&(payload + 34).to_le_bytes()).unwrap();
    let output = dir.path().join("changed.wav");
    assert!(recover_reader(&mut disk, &output, found).is_err());
    assert!(!output.exists());

    let mut fragmented = found.clone();
    fragmented.extents = Some(vec![(offset, 512), (offset + 512, size - 512)].into());
    let output = dir.path().join("changed-with-extents.wav");
    assert!(recover_reader(&mut disk, &output, &fragmented).is_err());
    assert!(!output.exists());
}

#[test]
fn large_tar_uses_entry_lengths_and_preserves_the_following_file() {
    let mut disk = tempfile::tempfile().unwrap();
    let payload = 65 * 1024 * 1024u64;
    let size = payload + 1536;
    let mut header = [0; 512];
    header[..5].copy_from_slice(b"a.bin");
    header[124..135].copy_from_slice(format!("{payload:011o}").as_bytes());
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    let checksum = header.iter().map(|&byte| u32::from(byte)).sum::<u32>();
    header[148..154].copy_from_slice(format!("{checksum:06o}").as_bytes());
    header[154] = 0;
    disk.write_all(&header).unwrap();
    disk.seek(SeekFrom::Start(size)).unwrap();
    disk.write_all(include_bytes!("fixtures/plain.zip"))
        .unwrap();

    let mut found = Vec::new();
    scan_reader(&mut disk, &AtomicBool::new(false), |event| {
        if let Event::Found(file) = event {
            found.push(file);
        }
    })
    .unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(
        (found[0].kind, found[0].size, found[0].validation),
        ("tar", size, Validation::StructureChecked)
    );
    assert_eq!(found[1].offset, size);

    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("archive.tar");
    recover_reader(&mut disk, &output, &found[0]).unwrap();
    assert_eq!(std::fs::metadata(output).unwrap().len(), size);

    disk.seek(SeekFrom::Start(size - 1)).unwrap();
    disk.write_all(b"x").unwrap();
    let output = dir.path().join("changed.tar");
    assert!(recover_reader(&mut disk, &output, &found[0]).is_err());
    assert!(!output.exists());
}

#[test]
fn matroska_and_webm_carve_only_finite_segments_with_media() {
    for (doc_type, kind) in [
        (b"matroska".as_slice(), "mkv"),
        (b"webm".as_slice(), "webm"),
        (b"matroska\0".as_slice(), "mkv"),
        (b"webm\0ignored".as_slice(), "webm"),
    ] {
        let mut data = vec![
            0x1a,
            0x45,
            0xdf,
            0xa3,
            0x83 + u8::try_from(doc_type.len()).unwrap(),
        ];
        data.extend_from_slice(&[0x42, 0x82, 0x80 + u8::try_from(doc_type.len()).unwrap()]);
        data.extend_from_slice(doc_type);
        data.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        let segment_size = data.len();
        data.push(0x80);
        // Info with TimestampScale, Tracks with an Opus TrackEntry, and a
        // Cluster with a Timestamp and SimpleBlock.
        let elements = [
            (0x1549_a966u32, b"\x2a\xd7\xb1\x83\x0f\x42\x40".as_slice()),
            (
                0x1654_ae6b,
                b"\xae\x92\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x02\x86\x86A_OPUS",
            ),
            (
                0x1f43_b675,
                b"\xe7\x81\x00\xa3\x87\x81\x00\x00\x80\xf8\xff\xfe",
            ),
        ];
        for (id, payload) in elements {
            data.extend_from_slice(&id.to_be_bytes());
            data.push(0x80 + u8::try_from(payload.len()).unwrap());
            data.extend_from_slice(payload);
        }
        data[segment_size] += u8::try_from(data.len() - segment_size - 1).unwrap();

        let scan = |bytes: &[u8]| {
            let mut candidates = Vec::new();
            scan_reader(
                &mut std::io::Cursor::new(bytes),
                &AtomicBool::new(false),
                |event| {
                    if let Event::Found(file) = event
                        && file.kind == kind
                    {
                        candidates.push(file);
                    }
                },
            )
            .unwrap();
            candidates
        };
        let files = scan(&data);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].size, data.len() as u64);
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join(kind);
        recover_reader(&mut std::io::Cursor::new(&data), &output, &files[0]).unwrap();
        assert_eq!(std::fs::read(output).unwrap(), data);
        assert!(scan(&data[..data.len() - 1]).is_empty());
        let mut malformed = data.clone();
        malformed.truncate(segment_size + 1);
        malformed[segment_size] = 0x92;
        for (id, _) in elements {
            malformed.extend_from_slice(&id.to_be_bytes());
            malformed.extend_from_slice(&[0x81, 0]);
        }
        assert!(scan(&malformed).is_empty());

        let cluster_size = data.len() - elements[2].1.len() - 1;
        let original_size = data[cluster_size];
        data[cluster_size] = 0xff;
        assert!(scan(&data).is_empty());
        data[cluster_size] = original_size;
        data[segment_size] = 0xff;
        assert!(scan(&data).is_empty());
    }
}

#[test]
fn rf64_and_bw64_use_64_bit_lengths_above_four_gib() {
    use std::sync::atomic::Ordering;

    let payload = 1u64 << 32;
    let size = payload + 80;
    for (signature, kind) in [(b"RF64", "rf64"), (b"BW64", "bw64")] {
        let mut disk = tempfile::tempfile().unwrap();
        disk.write_all(signature).unwrap();
        disk.write_all(b"\xff\xff\xff\xffWAVEds64\x1c\0\0\0")
            .unwrap();
        disk.write_all(&(size - 8).to_le_bytes()).unwrap();
        disk.write_all(&payload.to_le_bytes()).unwrap();
        disk.write_all(&[0; 12]).unwrap();
        disk.write_all(
            b"fmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x40\x1f\0\0\x01\0\x08\0data\xff\xff\xff\xff",
        )
        .unwrap();
        disk.set_len(size).unwrap();

        let cancel = AtomicBool::new(false);
        let mut found = None;
        scan_reader(&mut disk, &cancel, |event| {
            if let Event::Found(file) = event {
                found = Some(file);
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap();
        let found = found.unwrap();
        assert_eq!((found.kind, found.size), (kind, size));
    }
}

fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&u32::try_from(8 + payload.len()).unwrap().to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn minimal_moov(chunk_offset: u32) -> Vec<u8> {
    let mvhd = mp4_box(b"mvhd", &[0; 100]);
    let tkhd = mp4_box(b"tkhd", &[0; 84]);
    let mdhd = mp4_box(b"mdhd", &[0; 24]);
    let hdlr = mp4_box(b"hdlr", &[0; 24]);
    let stsd = mp4_box(b"stsd", &[0; 8]);
    let mut stco_payload = vec![0; 12];
    stco_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
    stco_payload[8..12].copy_from_slice(&chunk_offset.to_be_bytes());
    let stco = mp4_box(b"stco", &stco_payload);
    let stbl = mp4_box(b"stbl", &[stsd, stco].concat());
    let minf = mp4_box(b"minf", &stbl);
    let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat());
    let trak = mp4_box(b"trak", &[tkhd, mdia].concat());
    mp4_box(b"moov", &[mvhd, trak].concat())
}

#[test]
fn mp4_carves_faststart_and_standard_layouts_and_rejects_truncation_or_non_mp4_brands() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");

    let moov_len = u32::try_from(minimal_moov(0).len()).unwrap();
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let faststart = [
        ftyp.clone(),
        minimal_moov(ftyp_len + moov_len + 8),
        mdat.clone(),
    ]
    .concat();
    let standard = [ftyp, mdat, minimal_moov(ftyp_len + 8)].concat();

    let scan = |bytes: &[u8]| {
        let mut found = Vec::new();
        scan_reader(
            &mut std::io::Cursor::new(bytes),
            &AtomicBool::new(false),
            |event| {
                if let Event::Found(file) = event {
                    found.push(file);
                }
            },
        )
        .unwrap();
        found
    };

    for mp4 in [faststart, standard] {
        let mut image = vec![0; 64];
        image.extend_from_slice(&mp4);
        let zip_offset = image.len() as u64;
        image.extend_from_slice(include_bytes!("fixtures/plain.zip"));

        let files = scan(&image);
        assert_eq!(files.len(), 2);
        assert_eq!(
            (files[0].kind, files[0].offset, files[0].size, files[0].validation),
            ("mp4", 64, mp4.len() as u64, Validation::StructureChecked)
        );
        assert_eq!((files[1].kind, files[1].offset), ("zip", zip_offset));

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("clip.mp4");
        recover_reader(&mut std::io::Cursor::new(&image), &out, &files[0]).unwrap();
        assert_eq!(std::fs::read(out).unwrap(), mp4);

        assert!(scan(&mp4[..mp4.len() - 1]).is_empty());

        for brand in [b"qt  ", b"heic", b"M4A "] {
            let mut other = mp4.clone();
            other[8..12].copy_from_slice(brand);
            assert!(scan(&other).is_empty());
        }
    }
}

#[test]
fn mp4_only_filter_skips_other_video_and_media_formats() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let mp4 = [ftyp, mdat, minimal_moov(ftyp_len + 8)].concat();

    let mut image = vec![0; 32];
    image.extend_from_slice(include_bytes!("fixtures/real.png"));
    image.extend_from_slice(&[0; 32]);
    image.extend_from_slice(include_bytes!("fixtures/real.ogv"));
    image.extend_from_slice(&[0; 32]);
    image.extend_from_slice(&mp4);
    image.extend_from_slice(&[0; 32]);
    image.extend_from_slice(include_bytes!("fixtures/plain.zip"));

    let mut kinds = Vec::new();
    scan_reader_filtered(
        &mut std::io::Cursor::new(&image),
        ScanMedia::MP4_ONLY,
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                kinds.push(file.kind);
            }
        },
    )
    .unwrap();
    assert_eq!(kinds, vec!["mp4"]);
}

#[test]
fn mp4_uses_64_bit_largesize_boxes_above_four_gib() {
    use std::sync::atomic::Ordering;

    let ftyp = mp4_box(b"ftyp", b"mp42\0\0\0\0isommp42");
    let moov = minimal_moov(u32::try_from(ftyp.len()).unwrap() + 16);
    let mdat_size = (1u64 << 32) + 64;
    let total_size = ftyp.len() as u64 + mdat_size + moov.len() as u64;

    let mut disk = tempfile::tempfile().unwrap();
    disk.write_all(&ftyp).unwrap();
    disk.write_all(&1u32.to_be_bytes()).unwrap();
    disk.write_all(b"mdat").unwrap();
    disk.write_all(&mdat_size.to_be_bytes()).unwrap();
    disk.seek(SeekFrom::Start(ftyp.len() as u64 + mdat_size))
        .unwrap();
    disk.write_all(&moov).unwrap();
    assert_eq!(disk.metadata().unwrap().len(), total_size);

    let cancel = AtomicBool::new(false);
    let mut found = None;
    scan_reader(&mut disk, &cancel, |event| {
        if let Event::Found(file) = event {
            found = Some(file);
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap();
    let found = found.unwrap();
    assert_eq!(
        (found.kind, found.size, found.validation),
        ("mp4", total_size, Validation::StructureChecked)
    );
}
