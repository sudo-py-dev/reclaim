use reclaim::{Event, ScanMedia, Validation, recover_reader, scan_reader, scan_reader_filtered, scan_unused_reader_filtered};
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

fn mp4_box(kind: &[u8], payload: &[u8]) -> Vec<u8> {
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
    let sample_entry = mp4_box(b"avc1", &[0; 8]);
    let mut stsd_payload = vec![0; 8];
    stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
    stsd_payload.extend_from_slice(&sample_entry);
    let stsd = mp4_box(b"stsd", &stsd_payload);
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
fn mp4_only_mode_preserves_and_restores_selected_categories() {
    // Pictures-only selection must survive enabling and disabling MP4-only mode.
    let mut media = ScanMedia::from_bits(ScanMedia::PICTURES);
    assert!(media.contains_category(1));
    assert!(!media.contains_category(5));
    assert!(!media.is_mp4_only());

    media.toggle_category(8);
    assert!(media.is_mp4_only());
    assert!(!media.contains_category(1));
    assert!(media.allows_kind("mp4"));
    assert!(!media.allows_kind("jpg"));

    media.toggle_category(8);
    assert!(!media.is_mp4_only());
    assert!(media.contains_category(1));
    assert!(!media.contains_category(2));
    assert!(!media.contains_category(5));
    assert!(media.allows_kind("jpg"));
    assert!(!media.allows_kind("mp4"));

    // Multi-category selection is likewise preserved across MP4-only mode.
    let mut multi = ScanMedia::from_bits(ScanMedia::PICTURES | ScanMedia::DOCUMENTS);
    multi.toggle_mp4_only();
    assert!(multi.is_mp4_only());
    multi.toggle_mp4_only();
    assert!(!multi.is_mp4_only());
    assert!(multi.contains_category(1));
    assert!(multi.contains_category(2));
    assert!(!multi.contains_category(3));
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
fn sector_aligned_unused_scan_finds_mp4_in_free_clusters() {
    let mut image = vec![0u8; 2 * 1024 * 1024];
    // Minimal valid FAT12 volume: 512B sectors, 1 sector/cluster, 1 reserved, 2 FATs of 12 sectors, 16 root entries.
    image[0..3].copy_from_slice(b"\xeb\x3c\x90");
    image[11..13].copy_from_slice(&512u16.to_le_bytes());
    image[13] = 1;
    image[14..16].copy_from_slice(&1u16.to_le_bytes());
    image[16] = 2;
    image[17..19].copy_from_slice(&16u16.to_le_bytes());
    image[19..21].copy_from_slice(&4096u16.to_le_bytes());
    image[21] = 0xf8;
    image[22..24].copy_from_slice(&12u16.to_le_bytes());
    image[510..512].copy_from_slice(b"\x55\xaa");
    // Mark first two reserved FAT12 entries only; leave data clusters free.
    for table in [512usize, 13 * 512] {
        image[table..table + 3].copy_from_slice(&[0xf8, 0xff, 0xff]);
    }
    let heap = 26 * 512;
    let png = include_bytes!("fixtures/real.png");
    image[heap..heap + png.len()].copy_from_slice(png);

    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let mp4 = [ftyp, mdat, minimal_moov(ftyp_len + 8)].concat();
    let mp4_offset = heap + 4 * 512;
    image[mp4_offset..mp4_offset + mp4.len()].copy_from_slice(&mp4);

    let mut found = Vec::new();
    let len = image.len() as u64;
    scan_unused_reader_filtered(
        &mut std::io::Cursor::new(&image),
        len,
        ScanMedia::MP4_ONLY,
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                found.push((file.kind, file.offset, file.size));
            }
        },
    )
    .unwrap();
    assert_eq!(found, vec![("mp4", mp4_offset as u64, mp4.len() as u64)]);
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

#[test]
fn mp4_recognizes_64_bit_largesize_ftyp_boxes_and_enforces_payload_bounds() {
    let ftyp_payload = b"isom\0\0\x02\0isommp41";
    let ftyp_size = 16 + ftyp_payload.len() as u64;
    let mut ftyp = Vec::with_capacity(usize::try_from(ftyp_size).unwrap());
    ftyp.extend_from_slice(&1u32.to_be_bytes());
    ftyp.extend_from_slice(b"ftyp");
    ftyp.extend_from_slice(&ftyp_size.to_be_bytes());
    ftyp.extend_from_slice(ftyp_payload);

    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let moov = minimal_moov(u32::try_from(ftyp_size).unwrap() + 8);
    let mp4 = [ftyp, mdat, moov].concat();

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

    let mut image = vec![0; 32];
    image.extend_from_slice(&mp4);
    let files = scan(&image);
    assert_eq!(files.len(), 1);
    assert_eq!(
        (files[0].kind, files[0].offset, files[0].size, files[0].validation),
        ("mp4", 32, mp4.len() as u64, Validation::StructureChecked)
    );

    // Undersized 64-bit ftyp (< 24 bytes total / < 8 bytes payload) must be rejected.
    let mut too_small = mp4.clone();
    too_small[8..16].copy_from_slice(&20u64.to_be_bytes());
    assert!(scan(&too_small).is_empty());

    // Oversized 64-bit ftyp (> 16 + MAX_FTYP bytes) must be rejected.
    let mut too_large = mp4;
    too_large[8..16].copy_from_slice(&(16 + 4096 + 4u64).to_be_bytes());
    assert!(scan(&too_large).is_empty());
}

#[test]
fn mp4_includes_extension_boxes_only_when_valid_continuation_is_confirmed() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let ext = mp4_box(b"Xtra", b"vendor-metadata");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let udta = mp4_box(b"udta", b"user-data");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let ext_len = u32::try_from(ext.len()).unwrap();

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

    // 1. Extension box before moov/mdat and trailing extension box followed by known udta box.
    let moov = minimal_moov(ftyp_len + ext_len + 8);
    let with_confirmed_ext = [ftyp.clone(), ext.clone(), mdat.clone(), moov, ext.clone(), udta].concat();
    let files = scan(&with_confirmed_ext);
    assert_eq!(files.len(), 1);
    assert_eq!(
        (files[0].kind, files[0].offset, files[0].size),
        ("mp4", 0, with_confirmed_ext.len() as u64)
    );

    // 2. Trailing unrecognized box with no valid continuation must not be included,
    //    and an adjacent file boundary (ZIP) right after it must still be discovered.
    let base_moov = minimal_moov(ftyp_len + 8);
    let base_mp4 = [ftyp.clone(), mdat.clone(), base_moov].concat();
    let mut with_unconfirmed_trailing = base_mp4.clone();
    with_unconfirmed_trailing.extend_from_slice(&ext);
    let zip_offset = with_unconfirmed_trailing.len() as u64;
    with_unconfirmed_trailing.extend_from_slice(include_bytes!("fixtures/plain.zip"));

    let files = scan(&with_unconfirmed_trailing);
    assert_eq!(files.len(), 2);
    assert_eq!(
        (files[0].kind, files[0].offset, files[0].size),
        ("mp4", 0, base_mp4.len() as u64)
    );
    assert_eq!((files[1].kind, files[1].offset), ("zip", zip_offset));

    // 3. Back-to-back MP4 files must stop at the second ftyp boundary rather than merging.
    let back_to_back = [base_mp4.clone(), base_mp4.clone()].concat();
    let files = scan(&back_to_back);
    assert_eq!(files.len(), 2);
    assert_eq!(
        (files[0].kind, files[0].offset, files[0].size),
        ("mp4", 0, base_mp4.len() as u64)
    );
    assert_eq!(
        (files[1].kind, files[1].offset, files[1].size),
        ("mp4", base_mp4.len() as u64, base_mp4.len() as u64)
    );
}

#[test]
fn mp4_rejects_candidate_when_box_budget_is_exhausted_instead_of_truncating() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let moov = minimal_moov(ftyp_len + 8);
    let free_box = mp4_box(b"free", &[]);

    let mut image = Vec::with_capacity(ftyp.len() + mdat.len() + moov.len() + 100_005 * free_box.len());
    image.extend_from_slice(&ftyp);
    image.extend_from_slice(&mdat);
    image.extend_from_slice(&moov);
    for _ in 0..100_005 {
        image.extend_from_slice(&free_box);
    }

    let mut found = Vec::new();
    scan_reader(
        &mut std::io::Cursor::new(&image),
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                found.push(file);
            }
        },
    )
    .unwrap();
    assert!(found.is_empty());
}

#[test]
fn mp4_validates_moof_traf_and_tfhd_boxes() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let moov_len = u32::try_from(minimal_moov(0).len()).unwrap();
    let moov = minimal_moov(ftyp_len + moov_len + 8);
    let mfhd = mp4_box(b"mfhd", &[0; 8]);
    let trun = mp4_box(b"trun", &[0; 8]);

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

    // Valid fragmented MP4 with base-data-offset-present (0x1) + default-sample-duration-present (0x8) => 8 + 8 + 4 = 20B payload.
    let mut tfhd_payload = vec![0; 20];
    tfhd_payload[0..4].copy_from_slice(&0x0000_0009u32.to_be_bytes());
    tfhd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
    let valid_tfhd = mp4_box(b"tfhd", &tfhd_payload);
    let valid_traf = mp4_box(b"traf", &[valid_tfhd.clone(), trun.clone()].concat());
    let valid_moof = mp4_box(b"moof", &[mfhd.clone(), valid_traf].concat());
    let valid_fmp4 = [
        ftyp.clone(),
        moov.clone(),
        mdat.clone(),
        valid_moof,
        mdat.clone(),
    ]
    .concat();

    let files = scan(&valid_fmp4);
    assert_eq!(files.len(), 1);
    assert_eq!(
        (files[0].kind, files[0].size, files[0].validation),
        ("mp4", valid_fmp4.len() as u64, Validation::StructureChecked)
    );

    // Reject traf missing tfhd, duplicate tfhd, and malformed tfhd variants.
    let missing_tfhd_traf = mp4_box(b"traf", &trun);
    let dup_tfhd_traf = mp4_box(
        b"traf",
        &[valid_tfhd.clone(), valid_tfhd, trun.clone()].concat(),
    );
    let bad_version_tfhd = mp4_box(b"tfhd", &[1, 0, 0, 0, 0, 0, 0, 1]);
    let bad_version_traf = mp4_box(b"traf", &[bad_version_tfhd, trun.clone()].concat());
    let bad_len_tfhd = mp4_box(b"tfhd", &[0, 0, 0, 1, 0, 0, 0, 1]);
    let bad_len_traf = mp4_box(b"traf", &[bad_len_tfhd, trun.clone()].concat());
    let bad_flags_tfhd = mp4_box(b"tfhd", &[0, 0x04, 0, 0, 0, 0, 0, 1]);
    let bad_flags_traf = mp4_box(b"traf", &[bad_flags_tfhd, trun].concat());

    for bad_traf in [
        missing_tfhd_traf,
        dup_tfhd_traf,
        bad_version_traf,
        bad_len_traf,
        bad_flags_traf,
    ] {
        let bad_moof = mp4_box(b"moof", &[mfhd.clone(), bad_traf].concat());
        let bad_fmp4 = [
            ftyp.clone(),
            moov.clone(),
            mdat.clone(),
            bad_moof,
            mdat.clone(),
        ]
        .concat();
        assert!(scan(&bad_fmp4).is_empty());
    }
}

#[test]
fn mp4_validates_all_chunk_offsets_in_scan_and_recovery_and_allows_empty_fragmented_tables() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let valid_chunk = ftyp_len + 8;

    let build_stco_moov = |offsets: &[u32]| {
        let mvhd = mp4_box(b"mvhd", &[0; 100]);
        let tkhd = mp4_box(b"tkhd", &[0; 84]);
        let mdhd = mp4_box(b"mdhd", &[0; 24]);
        let hdlr = mp4_box(b"hdlr", &[0; 24]);
        let stsd = if offsets.is_empty() {
            mp4_box(b"stsd", &[0; 8])
        } else {
            let sample_entry = mp4_box(b"avc1", &[0; 8]);
            let mut stsd_payload = vec![0; 8];
            stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
            stsd_payload.extend_from_slice(&sample_entry);
            mp4_box(b"stsd", &stsd_payload)
        };
        let mut stco_payload = vec![0; 8 + offsets.len() * 4];
        stco_payload[4..8].copy_from_slice(&u32::try_from(offsets.len()).unwrap().to_be_bytes());
        for (idx, offset) in offsets.iter().enumerate() {
            let at = 8 + idx * 4;
            stco_payload[at..at + 4].copy_from_slice(&offset.to_be_bytes());
        }
        let stco = mp4_box(b"stco", &stco_payload);
        let stbl = mp4_box(b"stbl", &[stsd, stco].concat());
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat());
        let trak = mp4_box(b"trak", &[tkhd, mdia].concat());
        mp4_box(b"moov", &[mvhd, trak].concat())
    };

    let build_co64_moov = |offsets: &[u64]| {
        let mvhd = mp4_box(b"mvhd", &[0; 100]);
        let tkhd = mp4_box(b"tkhd", &[0; 84]);
        let mdhd = mp4_box(b"mdhd", &[0; 24]);
        let hdlr = mp4_box(b"hdlr", &[0; 24]);
        let stsd = if offsets.is_empty() {
            mp4_box(b"stsd", &[0; 8])
        } else {
            let sample_entry = mp4_box(b"avc1", &[0; 8]);
            let mut stsd_payload = vec![0; 8];
            stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
            stsd_payload.extend_from_slice(&sample_entry);
            mp4_box(b"stsd", &stsd_payload)
        };
        let mut co64_payload = vec![0; 8 + offsets.len() * 8];
        co64_payload[4..8].copy_from_slice(&u32::try_from(offsets.len()).unwrap().to_be_bytes());
        for (idx, offset) in offsets.iter().enumerate() {
            let at = 8 + idx * 8;
            co64_payload[at..at + 8].copy_from_slice(&offset.to_be_bytes());
        }
        let co64 = mp4_box(b"co64", &co64_payload);
        let stbl = mp4_box(b"stbl", &[stsd, co64].concat());
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat());
        let trak = mp4_box(b"trak", &[tkhd, mdia].concat());
        mp4_box(b"moov", &[mvhd, trak].concat())
    };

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

    // 1. Multi-block (> 1024 entries) valid stco table succeeds in scan and recovery.
    let many_valid = vec![valid_chunk; 1500];
    let valid_mp4 = [ftyp.clone(), mdat.clone(), build_stco_moov(&many_valid)].concat();
    let files = scan(&valid_mp4);
    assert_eq!(files.len(), 1);
    let dir = tempfile::tempdir().unwrap();
    recover_reader(
        &mut std::io::Cursor::new(&valid_mp4),
        &dir.path().join("ok.mp4"),
        &files[0],
    )
    .unwrap();

    // 2. Invalid middle offset (< ftyp_end or >= file size) is rejected during scan
    //    and also rejected during recovery if mutated after scanning.
    for bad_mid in [0u32, u32::try_from(valid_mp4.len()).unwrap()] {
        let mut bad_entries = many_valid.clone();
        bad_entries[750] = bad_mid;
        let bad_mp4 = [ftyp.clone(), mdat.clone(), build_stco_moov(&bad_entries)].concat();
        assert!(scan(&bad_mp4).is_empty());
        assert!(
            recover_reader(
                &mut std::io::Cursor::new(&bad_mp4),
                &dir.path().join(format!("bad_{bad_mid}.mp4")),
                &files[0],
            )
            .is_err()
        );
    }

    // 3. Invalid middle offset in co64 is likewise rejected.
    let bad_co64_mp4 = [
        ftyp.clone(),
        mdat.clone(),
        build_co64_moov(&[u64::from(valid_chunk), 4, u64::from(valid_chunk)]),
    ]
    .concat();
    assert!(scan(&bad_co64_mp4).is_empty());

    // 4. Empty stco table (count == 0) remains valid for fragmented MP4s.
    let mfhd = mp4_box(b"mfhd", &[0; 8]);
    let tfhd = mp4_box(b"tfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
    let traf = mp4_box(b"traf", &tfhd);
    let moof = mp4_box(b"moof", &[mfhd, traf].concat());
    let empty_table_fmp4 = [ftyp, build_stco_moov(&[]), moof, mdat].concat();
    let frag_files = scan(&empty_table_fmp4);
    assert_eq!(frag_files.len(), 1);
    recover_reader(
        &mut std::io::Cursor::new(&empty_table_fmp4),
        &dir.path().join("frag.mp4"),
        &frag_files[0],
    )
    .unwrap();
}

#[test]
fn mp4_validates_stsd_entry_bounds_and_requires_entry_for_nonempty_chunk_tables() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let valid_chunk = ftyp_len + 8;

    let build_moov_with_stsd = |stsd: Vec<u8>, chunk_offsets: &[u32]| {
        let mvhd = mp4_box(b"mvhd", &[0; 100]);
        let tkhd = mp4_box(b"tkhd", &[0; 84]);
        let mdhd = mp4_box(b"mdhd", &[0; 24]);
        let hdlr = mp4_box(b"hdlr", &[0; 24]);
        let mut stco_payload = vec![0; 8 + chunk_offsets.len() * 4];
        stco_payload[4..8]
            .copy_from_slice(&u32::try_from(chunk_offsets.len()).unwrap().to_be_bytes());
        for (idx, offset) in chunk_offsets.iter().enumerate() {
            let at = 8 + idx * 4;
            stco_payload[at..at + 4].copy_from_slice(&offset.to_be_bytes());
        }
        let stco = mp4_box(b"stco", &stco_payload);
        let stbl = mp4_box(b"stbl", &[stsd, stco].concat());
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat());
        let trak = mp4_box(b"trak", &[tkhd, mdia].concat());
        mp4_box(b"moov", &[mvhd, trak].concat())
    };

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

    // Baseline valid MP4 with 1 sample description entry and 1 chunk offset.
    let valid_entry = mp4_box(b"avc1", &[0; 8]);
    let mut valid_stsd_payload = vec![0; 8];
    valid_stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
    valid_stsd_payload.extend_from_slice(&valid_entry);
    let valid_stsd = mp4_box(b"stsd", &valid_stsd_payload);
    let valid_mp4 = [
        ftyp.clone(),
        mdat.clone(),
        build_moov_with_stsd(valid_stsd, &[valid_chunk]),
    ]
    .concat();
    let files = scan(&valid_mp4);
    assert_eq!(files.len(), 1);

    let dir = tempfile::tempdir().unwrap();
    let assert_format_rejection = |bad_mp4: &[u8], name: &str| {
        let mut candidate = files[0].clone();
        candidate.size = bad_mp4.len() as u64;
        let err = recover_reader(
            &mut std::io::Cursor::new(bad_mp4),
            &dir.path().join(name),
            &candidate,
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("failed format checks"),
            "unexpected recovery error: {err}"
        );
    };

    // 1. Empty stsd (entry_count == 0) paired with a nonempty chunk table must fail scan and recovery.
    let empty_stsd = mp4_box(b"stsd", &[0; 8]);
    let empty_stsd_with_chunks = [
        ftyp.clone(),
        mdat.clone(),
        build_moov_with_stsd(empty_stsd, &[valid_chunk]),
    ]
    .concat();
    assert!(scan(&empty_stsd_with_chunks).is_empty());
    assert_format_rejection(&empty_stsd_with_chunks, "empty_stsd.mp4");

    // 2. Declared entry_count exceeding stsd box boundary (8-byte payload claiming 1 entry,
    //    equal-length 1-entry payload claiming 2 entries) and undersized SampleEntry (< 8B payload)
    //    must fail scan and recovery with format-check errors.
    let mut truncated_stsd_payload = vec![0; 8];
    truncated_stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
    let truncated_stsd = mp4_box(b"stsd", &truncated_stsd_payload);

    let mut overcounted_stsd_payload = vec![0; 8];
    overcounted_stsd_payload[4..8].copy_from_slice(&2u32.to_be_bytes());
    overcounted_stsd_payload.extend_from_slice(&valid_entry);
    let overcounted_stsd = mp4_box(b"stsd", &overcounted_stsd_payload);

    let short_entry = mp4_box(b"avc1", &[0; 4]);
    let mut short_entry_stsd_payload = vec![0; 8];
    short_entry_stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
    short_entry_stsd_payload.extend_from_slice(&short_entry);
    let short_entry_stsd = mp4_box(b"stsd", &short_entry_stsd_payload);

    for (idx, bad_stsd) in [truncated_stsd, overcounted_stsd, short_entry_stsd]
        .into_iter()
        .enumerate()
    {
        let bad_mp4 = [
            ftyp.clone(),
            mdat.clone(),
            build_moov_with_stsd(bad_stsd, &[valid_chunk]),
        ]
        .concat();
        assert!(scan(&bad_mp4).is_empty());
        if idx == 1 {
            assert_eq!(bad_mp4.len(), valid_mp4.len());
        }
        assert_format_rejection(&bad_mp4, &format!("bad_stsd_{idx}.mp4"));
    }
}

#[test]
fn filtered_unused_scan_keeps_filtered_records_carvable_and_suppresses_selected_records() {
    let mut image = vec![0u8; 2 * 1024 * 1024];
    // Minimal valid FAT12 volume: 512B sectors, 1 sector/cluster, 1 reserved, 2 FATs of 12 sectors, 16 root entries.
    image[0..3].copy_from_slice(b"\xeb\x3c\x90");
    image[11..13].copy_from_slice(&512u16.to_le_bytes());
    image[13] = 1;
    image[14..16].copy_from_slice(&1u16.to_le_bytes());
    image[16] = 2;
    image[17..19].copy_from_slice(&16u16.to_le_bytes());
    image[19..21].copy_from_slice(&4096u16.to_le_bytes());
    image[21] = 0xf8;
    image[22..24].copy_from_slice(&12u16.to_le_bytes());
    image[510..512].copy_from_slice(b"\x55\xaa");
    for table in [512usize, 13 * 512] {
        image[table..table + 3].copy_from_slice(&[0xf8, 0xff, 0xff]);
    }
    let root = 25 * 512;
    let heap = 26 * 512;

    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let mp4 = [ftyp, mdat, minimal_moov(ftyp_len + 8)].concat();
    let mp4_len = u32::try_from(mp4.len()).unwrap();

    // Cluster 6 (heap + 4 * 512): deleted .MP4 record -> selected under MP4_ONLY,
    // so it must be emitted once from metadata and suppressed from duplicate carving.
    let selected_cluster = 6u16;
    let selected_offset = heap + usize::from(selected_cluster - 2) * 512;
    image[selected_offset..selected_offset + mp4.len()].copy_from_slice(&mp4);
    image[root..root + 11].copy_from_slice(b"\xe5KEPT   MP4");
    image[root + 11] = 0x20;
    image[root + 26..root + 28].copy_from_slice(&selected_cluster.to_le_bytes());
    image[root + 28..root + 32].copy_from_slice(&mp4_len.to_le_bytes());

    // Cluster 10 (heap + 8 * 512): deleted .MOV record whose bytes on disk are an isom MP4 ->
    // filtered out under MP4_ONLY ("mov"), so its extents must remain in the carve plan
    // and its offset must not be added to `known`, allowing carving to emit the MP4.
    let filtered_cluster = 10u16;
    let filtered_offset = heap + usize::from(filtered_cluster - 2) * 512;
    image[filtered_offset..filtered_offset + mp4.len()].copy_from_slice(&mp4);
    let entry2 = root + 32;
    image[entry2..entry2 + 11].copy_from_slice(b"\xe5ALIAS  MOV");
    image[entry2 + 11] = 0x20;
    image[entry2 + 26..entry2 + 28].copy_from_slice(&filtered_cluster.to_le_bytes());
    image[entry2 + 28..entry2 + 32].copy_from_slice(&mp4_len.to_le_bytes());

    // Cluster 14 (heap + 12 * 512): deleted .MP4 record whose bytes on disk are AVIF ->
    // must fail MP4 brand check and neither claim extents nor appear in MP4-only results.
    let avif = mp4_box(b"ftyp", b"avif\0\0\0\0avifmif1");
    let avif_cluster = 14u16;
    let avif_offset = heap + usize::from(avif_cluster - 2) * 512;
    image[avif_offset..avif_offset + avif.len()].copy_from_slice(&avif);
    let entry3 = root + 64;
    image[entry3..entry3 + 11].copy_from_slice(b"\xe5FAKE   MP4");
    image[entry3 + 11] = 0x20;
    image[entry3 + 26..entry3 + 28].copy_from_slice(&avif_cluster.to_le_bytes());
    image[entry3 + 28..entry3 + 32]
        .copy_from_slice(&u32::try_from(avif.len()).unwrap().to_le_bytes());

    let mut found = Vec::new();
    let len = image.len() as u64;
    scan_unused_reader_filtered(
        &mut std::io::Cursor::new(&image),
        len,
        ScanMedia::MP4_ONLY,
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                found.push((file.kind, file.offset, file.size, file.original_name));
            }
        },
    )
    .unwrap();

    assert_eq!(found.len(), 2);
    assert_eq!(
        found[0],
        (
            "mp4",
            selected_offset as u64,
            mp4.len() as u64,
            Some("_KEPT.MP4".to_owned()),
        )
    );
    assert_eq!(
        found[1],
        ("mp4", filtered_offset as u64, mp4.len() as u64, None)
    );
}

#[test]
fn nameless_ftyp_records_require_valid_mp4_header_and_brand_for_metadata_recovery() {
    let make_nonresident_data = |start_cluster: u16, clusters: u8, size: u64| {
        let mut attr = vec![0u8; 72];
        attr[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        attr[4..8].copy_from_slice(&72u32.to_le_bytes());
        attr[8] = 1;
        attr[24..32].copy_from_slice(&(u64::from(clusters) - 1).to_le_bytes());
        attr[32..34].copy_from_slice(&64u16.to_le_bytes());
        attr[40..48].copy_from_slice(&(u64::from(clusters) * 512).to_le_bytes());
        attr[48..56].copy_from_slice(&size.to_le_bytes());
        attr[56..64].copy_from_slice(&size.to_le_bytes());
        let [lo, hi] = start_cluster.to_le_bytes();
        attr[64..69].copy_from_slice(&[0x21, clusters, lo, hi, 0x00]);
        attr
    };
    let make_mft_record = |record_number: u32, flags: u16, attr: &[u8]| {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        rec[16..18].copy_from_slice(&1u16.to_le_bytes());
        rec[20..22].copy_from_slice(&56u16.to_le_bytes());
        rec[22..24].copy_from_slice(&flags.to_le_bytes());
        rec[28..32].copy_from_slice(&1024u32.to_le_bytes());
        rec[44..48].copy_from_slice(&record_number.to_le_bytes());
        // Resident $STANDARD_INFORMATION (0x10) without $FILE_NAME.
        let mut at = 56usize;
        rec[at..at + 4].copy_from_slice(&0x10u32.to_le_bytes());
        rec[at + 4..at + 8].copy_from_slice(&72u32.to_le_bytes());
        rec[at + 16..at + 20].copy_from_slice(&48u32.to_le_bytes());
        rec[at + 20..at + 22].copy_from_slice(&24u16.to_le_bytes());
        at += 72;
        rec[at..at + attr.len()].copy_from_slice(attr);
        at += attr.len();
        rec[at..at + 4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        let used = u32::try_from(at + 8).unwrap();
        rec[24..28].copy_from_slice(&used.to_le_bytes());
        // Preserve original bytes at both 512-byte sector tails and write the USN.
        let usn = 1u16.to_le_bytes();
        rec[48..50].copy_from_slice(&usn);
        for (i, tail) in [510usize, 1022].into_iter().enumerate() {
            let pair = [rec[tail], rec[tail + 1]];
            rec[50 + i * 2..52 + i * 2].copy_from_slice(&pair);
            rec[tail..tail + 2].copy_from_slice(&usn);
        }
        rec
    };

    let mut image = vec![0u8; 1024 * 1024];
    image[0..3].copy_from_slice(b"\xeb\x52\x90");
    image[3..11].copy_from_slice(b"NTFS    ");
    image[11..13].copy_from_slice(&512u16.to_le_bytes());
    image[13] = 1;
    image[40..48].copy_from_slice(&2048u64.to_le_bytes());
    image[48..56].copy_from_slice(&8u64.to_le_bytes());
    image[56..64].copy_from_slice(&16u64.to_le_bytes());
    image[64] = 0xf6;
    image[68] = 0xf6;
    image[510..512].copy_from_slice(b"\x55\xaa");

    // $MFT (record 0) and $Bitmap (record 6) at cluster 8 (offset 4096) and cluster 80.
    let mft_attr = make_nonresident_data(8, 64, 32 * 1024);
    image[4096..5120].copy_from_slice(&make_mft_record(0, 1, &mft_attr));
    let bitmap_attr = make_nonresident_data(80, 1, 256);
    image[4096 + 6 * 1024..4096 + 7 * 1024].copy_from_slice(&make_mft_record(6, 1, &bitmap_attr));
    // Mark clusters 0..95 occupied, leaving clusters >= 96 free.
    image[80 * 512..80 * 512 + 12].fill(0xff);

    // Record 16 (nameless deleted): genuine MP4 at cluster 100 -> must be classified as "mp4"
    // and eligible for metadata recovery (Validation::MetadataChecked).
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let mp4 = [ftyp, mdat, minimal_moov(ftyp_len + 8)].concat();
    let mp4_offset = 100usize * 512;
    image[mp4_offset..mp4_offset + mp4.len()].copy_from_slice(&mp4);
    let mp4_rec = make_mft_record(16, 0, &make_nonresident_data(100, 2, mp4.len() as u64));
    image[4096 + 16 * 1024..4096 + 17 * 1024].copy_from_slice(&mp4_rec);

    // Record 17 (nameless deleted): AVIF image at cluster 110 -> sniff_kind falls back to "mp4",
    // so exclude_known_files must reject it as MP4 rather than classifying AVIF as MP4.
    let avif = mp4_box(b"ftyp", b"avif\0\0\0\0avifmif1");
    let avif_offset = 110usize * 512;
    image[avif_offset..avif_offset + avif.len()].copy_from_slice(&avif);
    let avif_rec = make_mft_record(17, 0, &make_nonresident_data(110, 1, avif.len() as u64));
    image[4096 + 17 * 1024..4096 + 18 * 1024].copy_from_slice(&avif_rec);

    // Record 18 (nameless deleted): malformed ftyp size (17, not divisible by 4) at cluster 120 ->
    // must likewise be rejected rather than classified as MP4.
    let mut bad_ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    bad_ftyp[0..4].copy_from_slice(&17u32.to_be_bytes());
    let bad_offset = 120usize * 512;
    image[bad_offset..bad_offset + bad_ftyp.len()].copy_from_slice(&bad_ftyp);
    let bad_rec = make_mft_record(18, 0, &make_nonresident_data(120, 1, bad_ftyp.len() as u64));
    image[4096 + 18 * 1024..4096 + 19 * 1024].copy_from_slice(&bad_rec);

    let len = image.len() as u64;
    // Under ScanMedia::ALL, verify all three nameless MFT records reach metadata classification:
    // record 16 is classified as MetadataChecked "mp4", while AVIF and malformed ftyp stay Unverified "bin".
    let mut all_found = Vec::new();
    scan_unused_reader_filtered(
        &mut std::io::Cursor::new(&image),
        len,
        ScanMedia::ALL,
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                all_found.push((file.kind, file.offset, file.validation));
            }
        },
    )
    .unwrap();
    assert_eq!(
        all_found,
        vec![
            ("mp4", mp4_offset as u64, Validation::MetadataChecked),
            ("bin", avif_offset as u64, Validation::Unverified),
            ("bin", bad_offset as u64, Validation::Unverified),
        ]
    );

    let mut found = Vec::new();
    scan_unused_reader_filtered(
        &mut std::io::Cursor::new(&image),
        len,
        ScanMedia::MP4_ONLY,
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                found.push(file);
            }
        },
    )
    .unwrap();

    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].kind, found[0].offset, found[0].size, found[0].validation),
        (
            "mp4",
            mp4_offset as u64,
            mp4.len() as u64,
            Validation::MetadataChecked,
        )
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("recovered.mp4");
    recover_reader(&mut std::io::Cursor::new(&image), &out, &found[0]).unwrap();
    assert_eq!(std::fs::read(out).unwrap(), mp4);
}

#[test]
fn mp4_rejects_chunk_offset_in_free_box_between_mdats_and_duplicate_chunk_tables() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let mdat1 = mp4_box(b"mdat", b"first-media-chunk");
    let free_box = mp4_box(b"free", b"padding-between-mdats");
    let mdat2 = mp4_box(b"mdat", b"second-media-chunk");

    let mdat1_payload = u32::try_from(ftyp.len() + 8).unwrap();
    let free_payload = u32::try_from(ftyp.len() + mdat1.len() + 8).unwrap();
    let mdat2_payload = u32::try_from(ftyp.len() + mdat1.len() + free_box.len() + 8).unwrap();

    let make_stco = |offsets: &[u32]| {
        let mut payload = vec![0; 8 + offsets.len() * 4];
        payload[4..8].copy_from_slice(&u32::try_from(offsets.len()).unwrap().to_be_bytes());
        for (idx, off) in offsets.iter().enumerate() {
            payload[8 + idx * 4..12 + idx * 4].copy_from_slice(&off.to_be_bytes());
        }
        mp4_box(b"stco", &payload)
    };
    let make_moov = |stbl_children: Vec<u8>| {
        let mvhd = mp4_box(b"mvhd", &[0; 100]);
        let tkhd = mp4_box(b"tkhd", &[0; 84]);
        let mdhd = mp4_box(b"mdhd", &[0; 24]);
        let hdlr = mp4_box(b"hdlr", &[0; 24]);
        let sample_entry = mp4_box(b"avc1", &[0; 8]);
        let mut stsd_payload = vec![0; 8];
        stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_payload.extend_from_slice(&sample_entry);
        let stsd = mp4_box(b"stsd", &stsd_payload);
        let stbl = mp4_box(b"stbl", &[stsd, stbl_children].concat());
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat());
        let trak = mp4_box(b"trak", &[tkhd, mdia].concat());
        mp4_box(b"moov", &[mvhd, trak].concat())
    };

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

    // Valid: both offsets fall inside mdat1 and mdat2 payloads.
    let ok_mp4 = [
        ftyp.clone(),
        mdat1.clone(),
        free_box.clone(),
        mdat2.clone(),
        make_moov(make_stco(&[mdat1_payload, mdat2_payload])),
    ]
    .concat();
    assert_eq!(scan(&ok_mp4).len(), 1);

    // Invalid: middle offset falls inside the free box between mdat1 and mdat2.
    let bad_mid_free = [
        ftyp.clone(),
        mdat1.clone(),
        free_box.clone(),
        mdat2.clone(),
        make_moov(make_stco(&[mdat1_payload, free_payload, mdat2_payload])),
    ]
    .concat();
    assert!(scan(&bad_mid_free).is_empty());

    // Invalid: duplicate chunk tables (two stco boxes or stco + co64).
    let stco_one = make_stco(&[mdat1_payload]);
    let mut co64_payload = vec![0; 16];
    co64_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
    co64_payload[8..16].copy_from_slice(&u64::from(mdat2_payload).to_be_bytes());
    let co64_one = mp4_box(b"co64", &co64_payload);

    for dup_tables in [
        [stco_one.clone(), stco_one.clone()].concat(),
        [stco_one, co64_one].concat(),
    ] {
        let dup_mp4 = [
            ftyp.clone(),
            mdat1.clone(),
            free_box.clone(),
            mdat2.clone(),
            make_moov(dup_tables),
        ]
        .concat();
        assert!(scan(&dup_mp4).is_empty());
    }
}

#[test]
fn mp4_allows_eight_unknown_extension_boxes_before_known_box_and_stops_at_nine() {
    let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let ext = mp4_box(b"Xtra", b"ext");
    let mdat = mp4_box(b"mdat", b"video-frame-bytes");
    let udta = mp4_box(b"udta", b"tail");
    let ftyp_len = u32::try_from(ftyp.len()).unwrap();
    let base_mp4 = [ftyp, mdat, minimal_moov(ftyp_len + 8)].concat();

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

    // Exactly 8 unknown extension boxes followed by known udta box -> all included.
    let mut eight_ext = base_mp4.clone();
    for _ in 0..8 {
        eight_ext.extend_from_slice(&ext);
    }
    eight_ext.extend_from_slice(&udta);
    let files = scan(&eight_ext);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].size, eight_ext.len() as u64);

    // 9 unknown extension boxes followed by udta -> exceeds MAX_UNKNOWN_MP4_BOXES, stops at base_mp4.
    let mut nine_ext = base_mp4.clone();
    for _ in 0..9 {
        nine_ext.extend_from_slice(&ext);
    }
    nine_ext.extend_from_slice(&udta);
    let files = scan(&nine_ext);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].size, base_mp4.len() as u64);
}

#[test]
fn rejected_candidate_does_not_suppress_inner_allowed_files() {
    let pdf = b"%PDF-1.7\nhello\n%%EOF";

    // Build a minimal stored ZIP whose payload contains a PDF. Under DOCUMENTS-only
    // scanning, the outer ZIP is classified as "zip" (Archives -> rejected) and must
    // not set skip_until and suppress finding the embedded PDF.
    let name = b"note.bin";
    let mut crc_hasher = crc32fast::Hasher::new();
    crc_hasher.update(pdf);
    let crc = crc_hasher.finalize();
    let pdf_len = u32::try_from(pdf.len()).unwrap();
    let name_len = u16::try_from(name.len()).unwrap();

    let mut zip = Vec::new();
    zip.extend_from_slice(b"PK\x03\x04");
    zip.extend_from_slice(&20u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&crc.to_le_bytes());
    zip.extend_from_slice(&pdf_len.to_le_bytes());
    zip.extend_from_slice(&pdf_len.to_le_bytes());
    zip.extend_from_slice(&name_len.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(name);
    let pdf_offset = zip.len() as u64;
    zip.extend_from_slice(pdf);
    let cd_offset = u32::try_from(zip.len()).unwrap();
    zip.extend_from_slice(b"PK\x01\x02");
    zip.extend_from_slice(&20u16.to_le_bytes());
    zip.extend_from_slice(&20u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&crc.to_le_bytes());
    zip.extend_from_slice(&pdf_len.to_le_bytes());
    zip.extend_from_slice(&pdf_len.to_le_bytes());
    zip.extend_from_slice(&name_len.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u32.to_le_bytes());
    zip.extend_from_slice(&0u32.to_le_bytes());
    zip.extend_from_slice(name);
    let cd_size = u32::try_from(zip.len()).unwrap() - cd_offset;
    zip.extend_from_slice(b"PK\x05\x06");
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&1u16.to_le_bytes());
    zip.extend_from_slice(&1u16.to_le_bytes());
    zip.extend_from_slice(&cd_size.to_le_bytes());
    zip.extend_from_slice(&cd_offset.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());

    let mut found = Vec::new();
    scan_reader_filtered(
        &mut std::io::Cursor::new(&zip),
        ScanMedia::from_bits(ScanMedia::DOCUMENTS),
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                found.push((file.kind, file.offset));
            }
        },
    )
    .unwrap();
    assert_eq!(found, vec![("pdf", pdf_offset)]);
}

fn ntfs_resident_record(record_number: u32, name: &str, payload: &[u8]) -> Vec<u8> {
    let mut rec = vec![0u8; 1024];
    rec[0..4].copy_from_slice(b"FILE");
    rec[4..6].copy_from_slice(&48u16.to_le_bytes());
    rec[6..8].copy_from_slice(&3u16.to_le_bytes());
    rec[16..18].copy_from_slice(&1u16.to_le_bytes());
    rec[20..22].copy_from_slice(&56u16.to_le_bytes());
    rec[22..24].copy_from_slice(&0u16.to_le_bytes());
    rec[28..32].copy_from_slice(&1024u32.to_le_bytes());
    rec[44..48].copy_from_slice(&record_number.to_le_bytes());

    // $STANDARD_INFORMATION (0x10)
    let mut at = 56usize;
    rec[at..at + 4].copy_from_slice(&0x10u32.to_le_bytes());
    rec[at + 4..at + 8].copy_from_slice(&72u32.to_le_bytes());
    rec[at + 16..at + 20].copy_from_slice(&48u32.to_le_bytes());
    rec[at + 20..at + 22].copy_from_slice(&24u16.to_le_bytes());
    at += 72;

    // $FILE_NAME (0x30)
    let utf16: Vec<u16> = name.encode_utf16().collect();
    let fn_content_len = 66 + utf16.len() * 2;
    let fn_attr_len = (24 + fn_content_len).next_multiple_of(8);
    rec[at..at + 4].copy_from_slice(&0x30u32.to_le_bytes());
    rec[at + 4..at + 8].copy_from_slice(&u32::try_from(fn_attr_len).unwrap().to_le_bytes());
    rec[at + 16..at + 20].copy_from_slice(&u32::try_from(fn_content_len).unwrap().to_le_bytes());
    rec[at + 20..at + 22].copy_from_slice(&24u16.to_le_bytes());
    rec[at + 24..at + 32].copy_from_slice(&5u64.to_le_bytes());
    rec[at + 24 + 40..at + 24 + 48].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    rec[at + 24 + 48..at + 24 + 56].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    rec[at + 24 + 64] = u8::try_from(utf16.len()).unwrap();
    rec[at + 24 + 65] = 1;
    for (idx, unit) in utf16.iter().enumerate() {
        let pos = at + 24 + 66 + idx * 2;
        rec[pos..pos + 2].copy_from_slice(&unit.to_le_bytes());
    }
    at += fn_attr_len;

    // Resident unnamed $DATA (0x80)
    let data_attr_len = (24 + payload.len()).next_multiple_of(8);
    rec[at..at + 4].copy_from_slice(&0x80u32.to_le_bytes());
    rec[at + 4..at + 8].copy_from_slice(&u32::try_from(data_attr_len).unwrap().to_le_bytes());
    rec[at + 16..at + 20].copy_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
    rec[at + 20..at + 22].copy_from_slice(&24u16.to_le_bytes());
    rec[at + 24..at + 24 + payload.len()].copy_from_slice(payload);
    at += data_attr_len;

    rec[at..at + 4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
    let used = u32::try_from(at + 8).unwrap();
    rec[24..28].copy_from_slice(&used.to_le_bytes());

    let usn = 1u16.to_le_bytes();
    rec[48..50].copy_from_slice(&usn);
    for (i, tail) in [510usize, 1022].into_iter().enumerate() {
        let pair = [rec[tail], rec[tail + 1]];
        rec[50 + i * 2..52 + i * 2].copy_from_slice(&pair);
        rec[tail..tail + 2].copy_from_slice(&usn);
    }
    rec
}

#[test]
fn resident_ntfs_mp4_records_validate_ftyp_and_brand_in_both_scan_paths() {
    let valid_mp4_ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isommp41");
    let avif_ftyp = mp4_box(b"ftyp", b"avif\0\0\0\0avifmif1");
    let mut truncated_mp4_ftyp = valid_mp4_ftyp.clone();
    truncated_mp4_ftyp[0..4].copy_from_slice(&32u32.to_be_bytes());

    let valid_rec = ntfs_resident_record(16, "clip.mp4", &valid_mp4_ftyp);
    let avif_rec = ntfs_resident_record(17, "fake.mp4", &avif_ftyp);
    let truncated_rec = ntfs_resident_record(18, "short.mp4", &truncated_mp4_ftyp);

    // 1. Raw stream scan path (src/lib.rs): only valid MP4 brand & bounds is emitted.
    let raw = [valid_rec.clone(), avif_rec.clone(), truncated_rec.clone()].concat();
    for media in [ScanMedia::ALL, ScanMedia::MP4_ONLY] {
        let mut found = Vec::new();
        scan_reader_filtered(
            &mut std::io::Cursor::new(&raw),
            media,
            &AtomicBool::new(false),
            |event| {
                if let Event::Found(file) = event {
                    found.push((file.kind, file.original_name, file.offset));
                }
            },
        )
        .unwrap();
        assert_eq!(found, vec![("mp4", Some("clip.mp4".to_owned()), 0)]);
    }

    // 2. Unused-space allocation path (src/allocation.rs): resident records in $MFT
    //    must likewise validate MP4 ftyp bounds & brand.
    let make_nonresident_data = |start_cluster: u16, clusters: u8, size: u64| {
        let mut attr = vec![0u8; 72];
        attr[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        attr[4..8].copy_from_slice(&72u32.to_le_bytes());
        attr[8] = 1;
        attr[24..32].copy_from_slice(&(u64::from(clusters) - 1).to_le_bytes());
        attr[32..34].copy_from_slice(&64u16.to_le_bytes());
        attr[40..48].copy_from_slice(&(u64::from(clusters) * 512).to_le_bytes());
        attr[48..56].copy_from_slice(&size.to_le_bytes());
        attr[56..64].copy_from_slice(&size.to_le_bytes());
        let [lo, hi] = start_cluster.to_le_bytes();
        attr[64..69].copy_from_slice(&[0x21, clusters, lo, hi, 0x00]);
        attr
    };
    let make_system_record = |record_number: u32, attr: &[u8]| {
        let mut rec = vec![0u8; 1024];
        rec[0..4].copy_from_slice(b"FILE");
        rec[4..6].copy_from_slice(&48u16.to_le_bytes());
        rec[6..8].copy_from_slice(&3u16.to_le_bytes());
        rec[16..18].copy_from_slice(&1u16.to_le_bytes());
        rec[20..22].copy_from_slice(&56u16.to_le_bytes());
        rec[22..24].copy_from_slice(&1u16.to_le_bytes());
        rec[28..32].copy_from_slice(&1024u32.to_le_bytes());
        rec[44..48].copy_from_slice(&record_number.to_le_bytes());
        rec[56..56 + attr.len()].copy_from_slice(attr);
        rec[56 + attr.len()..60 + attr.len()].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        let used = u32::try_from(56 + attr.len() + 8).unwrap();
        rec[24..28].copy_from_slice(&used.to_le_bytes());
        let usn = 1u16.to_le_bytes();
        rec[48..50].copy_from_slice(&usn);
        for (i, tail) in [510usize, 1022].into_iter().enumerate() {
            let pair = [rec[tail], rec[tail + 1]];
            rec[50 + i * 2..52 + i * 2].copy_from_slice(&pair);
            rec[tail..tail + 2].copy_from_slice(&usn);
        }
        rec
    };

    let mut image = vec![0u8; 1024 * 1024];
    image[0..3].copy_from_slice(b"\xeb\x52\x90");
    image[3..11].copy_from_slice(b"NTFS    ");
    image[11..13].copy_from_slice(&512u16.to_le_bytes());
    image[13] = 1;
    image[40..48].copy_from_slice(&2048u64.to_le_bytes());
    image[48..56].copy_from_slice(&8u64.to_le_bytes());
    image[56..64].copy_from_slice(&16u64.to_le_bytes());
    image[64] = 0xf6;
    image[68] = 0xf6;
    image[510..512].copy_from_slice(b"\x55\xaa");

    image[4096..5120]
        .copy_from_slice(&make_system_record(0, &make_nonresident_data(8, 64, 32 * 1024)));
    image[4096 + 6 * 1024..4096 + 7 * 1024]
        .copy_from_slice(&make_system_record(6, &make_nonresident_data(80, 1, 256)));
    image[80 * 512..80 * 512 + 12].fill(0xff);

    image[4096 + 16 * 1024..4096 + 17 * 1024].copy_from_slice(&valid_rec);
    image[4096 + 17 * 1024..4096 + 18 * 1024].copy_from_slice(&avif_rec);
    image[4096 + 18 * 1024..4096 + 19 * 1024].copy_from_slice(&truncated_rec);

    let len = image.len() as u64;
    for media in [ScanMedia::ALL, ScanMedia::MP4_ONLY] {
        let mut found = Vec::new();
        scan_unused_reader_filtered(
            &mut std::io::Cursor::new(&image),
            len,
            media,
            &AtomicBool::new(false),
            |event| {
                if let Event::Found(file) = event {
                    found.push((file.kind, file.original_name));
                }
            },
        )
        .unwrap();
        assert_eq!(found, vec![("mp4", Some("clip.mp4".to_owned()))]);
    }
}

#[test]
fn rejected_ntfs_record_does_not_skip_embedded_allowed_files() {
    let pdf = b"%PDF-1.7\nhello\n%%EOF";
    let record = ntfs_resident_record(20, "blob.bin", pdf);

    // Under DOCUMENTS-only, the "bin" NTFS record is rejected and must not advance
    // skip_until past the 1024-byte record, so the embedded PDF is still carved.
    let mut docs_found = Vec::new();
    scan_reader_filtered(
        &mut std::io::Cursor::new(&record),
        ScanMedia::from_bits(ScanMedia::DOCUMENTS),
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                docs_found.push((file.kind, file.original_name));
            }
        },
    )
    .unwrap();
    assert_eq!(docs_found, vec![("pdf", None)]);

    // Under ALL, the NTFS record is accepted and advances skip_until past the
    // record so its interior is not redundantly carved.
    let mut all_found = Vec::new();
    scan_reader_filtered(
        &mut std::io::Cursor::new(&record),
        ScanMedia::ALL,
        &AtomicBool::new(false),
        |event| {
            if let Event::Found(file) = event {
                all_found.push((file.kind, file.original_name));
            }
        },
    )
    .unwrap();
    assert_eq!(all_found, vec![("bin", Some("blob.bin".to_owned()))]);
}
