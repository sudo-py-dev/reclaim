use reclaim::{Event, Found, Validation, recover_reader, scan_reader};
use std::{io::Cursor, sync::atomic::AtomicBool};

fn boxed(kind: &str, payload: &[u8]) -> Vec<u8> {
    let mut bytes = u32::try_from(payload.len() + 8)
        .unwrap()
        .to_be_bytes()
        .to_vec();
    bytes.extend_from_slice(kind.as_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn ftyp(brand: &str) -> Vec<u8> {
    boxed("ftyp", &[brand.as_bytes(), &[0; 4], b"isom"].concat())
}

fn moov(children: &[&str]) -> Vec<u8> {
    let payload = children
        .iter()
        .flat_map(|kind| boxed(kind, &[0; 24]))
        .collect::<Vec<_>>();
    boxed("moov", &payload)
}

fn mdat() -> Vec<u8> {
    boxed("mdat", &[0x5a; 64])
}

fn scan(disk: &[u8]) -> Vec<Found> {
    let mut found = Vec::new();
    scan_reader(&mut Cursor::new(disk), &AtomicBool::new(false), |event| {
        if let Event::Found(file) = event {
            found.push(file);
        }
    })
    .unwrap();
    found
}

/// Places `file` between filler that is not part of any format.
fn on_disk(file: &[u8]) -> Vec<u8> {
    [&[0xee; 1000][..], file, &[0xee; 1000]].concat()
}

fn mp4_files(disk: &[u8]) -> Vec<Found> {
    scan(disk)
        .into_iter()
        .filter(|file| file.kind == "mp4")
        .collect()
}

#[test]
fn fast_start_and_standard_layouts_are_carved_with_exact_bounds() {
    let layouts = [
        [ftyp("isom"), moov(&["mvhd", "trak"]), mdat()],
        [ftyp("mp42"), mdat(), moov(&["mvhd", "trak"])],
    ];
    for layout in layouts {
        let file = layout.concat();
        let disk = on_disk(&file);
        let found = mp4_files(&disk);
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].offset, found[0].size, found[0].validation),
            (1000, file.len() as u64, Validation::StructureChecked)
        );
    }
}

#[test]
fn fragmented_layout_and_64_bit_media_box_are_carved() {
    let mut media = vec![0, 0, 0, 1];
    media.extend_from_slice(b"mdat");
    media.extend_from_slice(&(16u64 + 64).to_be_bytes());
    media.extend_from_slice(&[0x5a; 64]);
    let file = [
        ftyp("iso5"),
        moov(&["mvhd", "trak"]),
        boxed("moof", &[0; 16]),
        mdat(),
        boxed("moof", &[0; 16]),
        media,
    ]
    .concat();
    let found = mp4_files(&on_disk(&file));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].size, file.len() as u64);
}

#[test]
fn the_chain_ends_at_the_first_unknown_box() {
    let file = [ftyp("isom"), moov(&["mvhd", "trak"]), mdat()].concat();
    let disk = on_disk(&[file.as_slice(), &boxed("junk", &[1; 32])].concat());
    let found = mp4_files(&disk);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].size, file.len() as u64);
}

#[test]
fn incomplete_or_other_formats_are_not_carved() {
    let rejected = [
        // No movie box.
        [ftyp("isom"), mdat()].concat(),
        // No media data.
        [ftyp("isom"), moov(&["mvhd", "trak"])].concat(),
        // The movie box lacks a header or a track.
        [ftyp("isom"), moov(&["trak"]), mdat()].concat(),
        [ftyp("isom"), moov(&["mvhd"]), mdat()].concat(),
        // Two movie boxes.
        [
            ftyp("isom"),
            moov(&["mvhd", "trak"]),
            moov(&["mvhd", "trak"]),
            mdat(),
        ]
        .concat(),
        // Brands of other formats.
        [ftyp("qt  "), moov(&["mvhd", "trak"]), mdat()].concat(),
        [ftyp("heic"), moov(&["mvhd", "trak"]), mdat()].concat(),
    ];
    for file in rejected {
        assert!(mp4_files(&on_disk(&file)).is_empty());
    }
}

#[test]
fn a_truncated_file_is_not_carved() {
    let file = [ftyp("isom"), moov(&["mvhd", "trak"]), mdat()].concat();
    let cut = &file[..file.len() - 1];
    assert!(mp4_files(cut).is_empty());
}

#[test]
fn a_carved_file_recovers_and_a_changed_source_is_rejected() {
    let file = [ftyp("isom"), moov(&["mvhd", "trak"]), mdat()].concat();
    let mut disk = on_disk(&file);
    let found = mp4_files(&disk).remove(0);
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("clip.mp4");
    recover_reader(&mut Cursor::new(&disk), &output, &found).unwrap();
    assert_eq!(std::fs::read(&output).unwrap(), file);

    // Dropping the movie box type makes the recovered bytes fail the check.
    let at = 1000 + ftyp("isom").len() + 4;
    disk[at..at + 4].copy_from_slice(b"free");
    let changed = dir.path().join("changed.mp4");
    assert!(recover_reader(&mut Cursor::new(&disk), &changed, &found).is_err());
    assert!(!changed.exists());
}

#[test]
fn a_64_bit_ftyp_header_is_carved() {
    let mut ftyp = vec![0, 0, 0, 1];
    ftyp.extend_from_slice(b"ftyp");
    ftyp.extend_from_slice(&24u64.to_be_bytes());
    ftyp.extend_from_slice(b"isom\0\0\0\0");
    let file = [ftyp, moov(&["mvhd", "trak"]), mdat()].concat();
    let found = mp4_files(&on_disk(&file));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].size, file.len() as u64);
}

#[test]
fn a_chain_box_running_to_the_end_of_the_file_is_not_carved() {
    let mut open_ended = vec![0, 0, 0, 0];
    open_ended.extend_from_slice(b"mdat");
    open_ended.extend_from_slice(&[0x5a; 64]);
    let file = [ftyp("isom"), moov(&["mvhd", "trak"]), open_ended].concat();
    assert!(mp4_files(&on_disk(&file)).is_empty());
}

#[test]
fn a_chain_box_with_a_cut_off_64_bit_size_is_not_carved() {
    let mut cut_off = vec![0, 0, 0, 1];
    cut_off.extend_from_slice(b"mdat");
    cut_off.extend_from_slice(&[0; 4]);
    let file = [
        ftyp("isom"),
        moov(&["mvhd", "trak"]),
        mdat(),
        boxed("moof", &[0; 16]),
        cut_off,
    ]
    .concat();
    assert!(mp4_files(&[&[0xee; 1000][..], &file].concat()).is_empty());
}
