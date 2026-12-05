use super::*;
use std::io::Write;

/// A 4100-byte source ending in "data", opened by path as the app opens a
/// source. An anonymous temporary file is opened delete-on-close on Windows,
/// and the independent reader recovery uses cannot reopen such a handle.
/// The returned path deletes the file when dropped.
fn source_file() -> (tempfile::TempPath, std::fs::File) {
    let mut named = tempfile::NamedTempFile::new().unwrap();
    named.write_all(&[0; 4096]).unwrap();
    named.write_all(b"data").unwrap();
    let path = named.into_temp_path();
    let file = std::fs::File::open(&path).unwrap();
    (path, file)
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires RECLAIM_TEST_DEVICE and RECLAIM_TEST_DESTINATION on that USB volume"]
fn live_usb_export_to_source_drive_is_blocked_before_any_write() {
    let source = PathBuf::from(std::env::var_os("RECLAIM_TEST_DEVICE").unwrap());
    let directory = PathBuf::from(std::env::var_os("RECLAIM_TEST_DESTINATION").unwrap());
    assert_eq!(
        drives::destination(&source, &directory),
        drives::Destination::SameDrive
    );
    let before = std::fs::read_dir(&directory).unwrap().count();
    let mut app = Reclaim::default();
    app.scanned_source = Some(source);
    app.results = vec![Found {
        offset: 0,
        size: 4,
        kind: "txt",
        selected: true,
        validation: reclaim::Validation::Unverified,
        original_name: Some("must-not-be-written.txt".into()),
        resident_data: Some(Arc::from(&b"data"[..])),
        ntfs: None,
        extents: None,
    }];
    app.export(directory.clone());
    assert!(!app.export_job.active);
    assert!(app.export_job.receiver.is_none());
    assert!(app.recovery_status.contains("different physical drive"));
    assert_eq!(std::fs::read_dir(directory).unwrap().count(), before);
}

#[test]
fn recovery_exports_only_selected_files_matching_current_filters() {
    for (category, query, expected) in [
        (1, "", vec!["photo.png"]),
        (3, "", vec!["backup.zip"]),
        (0, "PHOTO", vec!["photo.png"]),
        (3, "photo", vec![]),
        (0, "", vec!["backup.zip", "photo.png"]),
        (2, "", vec![]),
    ] {
        let directory_temp = tempfile::tempdir().unwrap();
        let directory = directory_temp.path().join("filter-export");
        std::fs::create_dir_all(&directory).unwrap();
        let source = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
        let mut app = Reclaim::default();
        app.scanned_source = Some(source.clone());
        app.source_handle = Some(Arc::new(std::fs::File::open(source).unwrap()));
        app.category = category;
        app.filter = query.into();
        app.results = [
            ("png", "photo.png", true),
            ("zip", "backup.zip", true),
            ("pdf", "notes.pdf", false),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (kind, name, selected))| Found {
            offset: i as u64 * 4096,
            size: 4,
            kind,
            selected,
            validation: reclaim::Validation::MetadataChecked,
            original_name: Some(name.into()),
            resident_data: Some(Arc::from(&b"data"[..])),
            ntfs: None,
            extents: None,
        })
        .collect();
        app.export(directory.clone());
        if expected.is_empty() {
            assert!(!app.export_job.active);
            assert!(app.export_job.receiver.is_none());
        } else {
            let result = app
                .export_job
                .receiver
                .as_ref()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            assert_eq!(result, Ok(expected.len()));
        }
        let mut actual: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        actual.sort();
        assert_eq!(actual, expected, "category={category}, query={query}");
        for name in actual {
            assert_eq!(std::fs::read(directory.join(name)).unwrap(), b"data");
        }
    }
}

#[test]
fn stopping_scan_preserves_selected_partial_results() {
    let mut app = Reclaim::default();
    app.busy = true;
    app.cancel.store(true, Ordering::Relaxed);
    let (tx, rx) = mpsc::sync_channel(4);
    app.receiver = Some(rx);
    tx.send(Message::Scan(Event::Found(Found {
        offset: 0,
        size: 4,
        kind: "png",
        selected: true,
        validation: reclaim::Validation::MetadataChecked,
        original_name: Some("photo.png".into()),
        resident_data: Some(Arc::from(&b"data"[..])),
        ntfs: None,
        extents: None,
    })))
    .unwrap();
    tx.send(Message::Done {
        result: Ok(()),
        stopped: true,
    })
    .unwrap();
    app.poll();
    assert!(!app.busy);
    assert!(app.scan_stopped);
    assert_eq!(app.recovery_files().len(), 1);
    assert!(app.status.starts_with("Scan stopped."));
}

#[test]
fn automatic_drive_updates_preserve_selection_and_scan_results() {
    let drive = |name: &str| drives::Drive {
        path: format!("/dev/{name}").into(),
        name: name.into(),
        name_is_message: false,
        size: 64_000_000_000,
        kind: "USB drive".into(),
        location: "Not mounted".into(),
        mounted: false,
        encrypted: false,
        sector_size: 512,
        phone: false,
        unlocked: false,
        parent: None,
        system: false,
    };
    let mut app = Reclaim::default();
    app.drives = vec![drive("usb1")];
    app.source = Some("/dev/usb1".into());
    app.scanned_source = app.source.clone();
    app.busy = true;
    app.scanned = 4096;
    app.apply_drive_update(Ok(vec![drive("usb1"), drive("usb2")]));
    assert_eq!(
        app.source.as_deref(),
        Some(std::path::Path::new("/dev/usb1"))
    );
    assert!(app.busy);
    assert_eq!(app.scanned, 4096);
    app.apply_drive_update(Err("temporary discovery error".into()));
    assert_eq!(app.drives.len(), 2);
    assert!(app.source.is_some());
    app.apply_drive_update(Ok(vec![drive("usb2")]));
    assert!(app.source.is_none());
    assert_eq!(
        app.scanned_source.as_deref(),
        Some(std::path::Path::new("/dev/usb1"))
    );
    assert!(app.busy); // The active reader owns its handle and reports completion/errors.
    assert!(app.drives_error.is_none());
    app.source = Some("/media/backup.img".into());
    app.apply_drive_update(Ok(vec![]));
    assert_eq!(
        app.source.as_deref(),
        Some(std::path::Path::new("/media/backup.img"))
    );
}

#[test]
fn scan_feedback_tracks_checks_and_preserves_the_stop_request() {
    let mut app = Reclaim::default();
    app.busy = true;
    let (tx, rx) = mpsc::sync_channel(8);
    app.receiver = Some(rx);
    tx.send(Message::Scan(Event::Checking {
        offset: 4096,
        kind: "png",
        bytes: 8192,
    }))
    .unwrap();
    app.poll();
    assert_eq!(app.scanned, 4096);
    let (_, kind, bytes, _) = app.scan_activity.unwrap();
    assert_eq!((kind, bytes), ("png", 8192));
    assert!(app.last_scan_update.is_some());
    tx.send(Message::Scan(Event::Progress(8192))).unwrap();
    app.poll();
    assert!(app.scan_activity.is_none());
    app.stop_operation();
    let stopping = app.status.clone();
    tx.send(Message::Scan(Event::Checking {
        offset: 8192,
        kind: "jpg",
        bytes: 16384,
    }))
    .unwrap();
    app.poll();
    assert_eq!(app.status, stopping);
    tx.send(Message::Done {
        result: Ok(()),
        stopped: true,
    })
    .unwrap();
    app.poll();
    assert!(!app.busy);
    assert!(app.scan_activity.is_none());
    assert!(app.scan_stopped);
}

#[test]
fn unused_space_progress_does_not_jump_to_the_physical_disk_offset() {
    let mut app = Reclaim::default();
    app.busy = true;
    let (tx, rx) = mpsc::sync_channel(8);
    app.receiver = Some(rx);
    tx.send(Message::Scan(Event::UnusedSpace {
        bytes: 4096,
        filesystem: "NTFS",
    }))
    .unwrap();
    tx.send(Message::Scan(Event::Progress(512))).unwrap();
    tx.send(Message::Scan(Event::Checking {
        offset: 50 * 1024 * 1024,
        kind: "zip",
        bytes: 1024,
    }))
    .unwrap();
    app.poll();
    assert!(app.unused_scan && app.allocation_ready);
    assert_eq!(app.total, 4096);
    assert_eq!(app.scanned, 512);
    let since = app.scan_activity.unwrap().3;
    tx.send(Message::Scan(Event::Progress(512))).unwrap();
    tx.send(Message::Scan(Event::Checking {
        offset: 50 * 1024 * 1024,
        kind: "zip",
        bytes: 2048,
    }))
    .unwrap();
    app.poll();
    assert_eq!(app.scan_activity.unwrap().3, since);
}

#[test]
fn scan_total_stays_unknown_until_unused_space_is_mapped() {
    let source = tempfile::NamedTempFile::new().unwrap();
    source.as_file().set_len(8192).unwrap();
    let mut app = Reclaim::default();
    app.source = Some(source.path().to_owned());
    app.start();
    assert_eq!(app.source_size, Some(8192));
    assert_eq!(app.total, 0);
    assert!(!app.allocation_ready);
    app.stop_operation();
}

#[test]
fn recovery_reads_offsets_beyond_the_unused_byte_total() {
    let (_path, source) = source_file();
    let directory = tempfile::tempdir().unwrap();
    let mut app = Reclaim::default();
    app.scanned_source = Some("test-volume".into());
    app.source_handle = Some(Arc::new(source));
    app.source_size = Some(4100);
    app.total = 512; // Free space is smaller than the physical file offset.
    app.results = vec![Found {
        offset: 4096,
        size: 4,
        kind: "txt",
        selected: true,
        validation: reclaim::Validation::Unverified,
        original_name: Some("recovered.txt".into()),
        resident_data: None,
        ntfs: None,
        extents: None,
    }];
    app.export(directory.path().to_owned());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while app.export_job.active && std::time::Instant::now() < deadline {
        app.poll();
        std::thread::yield_now();
    }
    assert!(!app.export_job.active, "export did not finish");
    assert!(
        app.recovery_status.starts_with("Saved"),
        "{}",
        app.recovery_status
    );
    assert_eq!(
        std::fs::read(directory.path().join("recovered.txt")).unwrap(),
        b"data"
    );
}

#[test]
fn disconnected_workers_stop_busy_state_without_overwriting_completed_results() {
    let mut app = Reclaim::default();
    app.busy = true;
    let (tx, rx) = mpsc::sync_channel(1);
    app.receiver = Some(rx);
    drop(tx);
    app.poll();
    assert!(!app.busy);
    assert!(app.receiver.is_none());
    assert!(app.scan_error.is_some());
    let status = app.status.clone();
    app.poll();
    assert_eq!(app.status, status);

    // A lost recovery worker reports beside Recover and leaves a scan alone.
    let mut app = Reclaim::default();
    app.busy = true;
    let (_scan, rx) = mpsc::sync_channel(1);
    app.receiver = Some(rx);
    app.status = "Scanning for recoverable files…".into();
    app.export_job.active = true;
    let (tx, rx) = mpsc::sync_channel::<Result<usize, String>>(1);
    app.export_job.receiver = Some(rx);
    drop(tx);
    app.poll();
    assert!(!app.export_job.active);
    assert!(app.export_job.receiver.is_none());
    assert!(app.recovery_status.contains("Recovery ended unexpectedly"));
    assert!(app.busy);
    assert!(app.scan_error.is_none());
    assert_eq!(app.status, "Scanning for recoverable files…");
}

#[test]
fn skipped_ranges_are_merged_and_completion_reports_incomplete_coverage() {
    let mut app = Reclaim::default();
    app.busy = true;
    let (tx, rx) = mpsc::channel();
    app.receiver = Some(rx);
    for offset in [4096, 8192, 20480] {
        tx.send(Message::Scan(Event::Unreadable {
            offset,
            bytes: 4096,
        }))
        .unwrap();
    }
    tx.send(Message::Done {
        result: Ok(()),
        stopped: false,
    })
    .unwrap();
    app.poll();
    assert_eq!(app.unreadable, vec![(4096, 8192), (20480, 4096)]);
    assert!(!app.busy);
    assert!(app.scan_error.is_none());
    assert!(app.status.contains("unreadable areas"));
}

#[test]
fn stop_pressed_after_the_scan_finished_keeps_the_completed_result() {
    let mut app = Reclaim::default();
    app.busy = true;
    let (tx, rx) = mpsc::channel();
    app.receiver = Some(rx);
    // The worker scanned to the end and queued its result...
    tx.send(Message::Scan(Event::Unreadable {
        offset: 4096,
        bytes: 512,
    }))
    .unwrap();
    tx.send(Message::Done {
        result: Ok(()),
        stopped: false,
    })
    .unwrap();
    // ...then Stop is pressed before the next poll picks it up.
    app.stop_operation();
    app.poll();
    assert!(!app.busy);
    assert!(!app.scan_stopped);
    assert!(app.status.contains("unreadable areas"), "{}", app.status);
}

#[test]
fn source_access_failure_offers_elevation_only_when_requested_by_the_worker() {
    for denied in [false, true] {
        let mut app = Reclaim::default();
        app.busy = true;
        let (tx, rx) = mpsc::channel();
        app.receiver = Some(rx);
        if denied {
            tx.send(Message::SourceAccessDenied).unwrap();
        }
        tx.send(Message::Done {
            result: Err("source could not be opened".into()),
            stopped: false,
        })
        .unwrap();
        drop(tx);
        app.poll();
        assert!(!app.busy);
        assert!(app.scan_error.is_some());
        assert_eq!(app.needs_administrator, denied);
        assert!(app.results.is_empty());
    }
}

/// A source with a file at 4096, held open the way a running scan holds it.
fn scanned_source(app: &mut Reclaim) -> (tempfile::TempPath, Arc<std::fs::File>) {
    let (path, source) = source_file();
    let handle = Arc::new(source);
    app.scanned_source = Some("test-volume".into());
    app.source_handle = Some(Arc::clone(&handle));
    app.source_size = Some(4100);
    app.results = vec![Found {
        offset: 4096,
        size: 4,
        kind: "txt",
        selected: true,
        validation: reclaim::Validation::Unverified,
        original_name: Some("recovered.txt".into()),
        resident_data: None,
        ntfs: None,
        extents: None,
    }];
    (path, handle)
}

fn finish_recovery(app: &mut Reclaim) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while app.export_job.active && std::time::Instant::now() < deadline {
        app.poll();
        std::thread::yield_now();
    }
    assert!(!app.export_job.active, "recovery did not finish");
    assert!(
        app.recovery_status.starts_with("Saved"),
        "{}",
        app.recovery_status
    );
}

#[test]
fn recovery_while_scanning_keeps_the_scan_running_and_its_cursor_in_place() {
    use std::io::{Seek, SeekFrom};
    let mut app = Reclaim::default();
    let (_path, handle) = scanned_source(&mut app);
    // The scan is mid-way: it owns the receiver, the stop flag and a cursor.
    app.busy = true;
    let (scan, rx) = mpsc::sync_channel(4);
    app.receiver = Some(rx);
    app.status = "Scanning for recoverable files…".into();
    let scan_cancel = Arc::clone(&app.cancel);
    (&*handle).seek(SeekFrom::Start(1234)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    app.export(directory.path().to_owned());
    assert!(app.export_job.active);
    assert!(app.busy);
    finish_recovery(&mut app);
    assert_eq!(
        std::fs::read(directory.path().join("recovered.txt")).unwrap(),
        b"data"
    );
    // A cloned handle shares this cursor; recovery must not have moved it.
    assert_eq!((&*handle).stream_position().unwrap(), 1234);
    assert!(app.busy);
    assert!(!scan_cancel.load(Ordering::Relaxed));
    assert_eq!(app.status, "Scanning for recoverable files…");
    assert!(app.recovery_status.starts_with("Saved 1 file."));
    // The scan keeps reporting into the same state afterwards.
    scan.send(Message::Scan(Event::Progress(10))).unwrap();
    app.poll();
    assert_eq!(app.scanned, 10);
}

#[test]
fn stopping_recovery_and_stopping_the_scan_are_independent() {
    let mut app = Reclaim::default();
    app.busy = true;
    app.export_job.active = true;
    app.stop_recovery();
    assert!(app.export_job.cancel.load(Ordering::Relaxed));
    assert!(!app.cancel.load(Ordering::Relaxed));
    let mut app = Reclaim::default();
    app.busy = true;
    app.export_job.active = true;
    app.stop_operation();
    assert!(app.cancel.load(Ordering::Relaxed));
    assert!(!app.export_job.cancel.load(Ordering::Relaxed));
}

#[test]
fn a_second_recovery_cannot_start_while_one_runs() {
    let mut app = Reclaim::default();
    let _source = scanned_source(&mut app);
    app.export_job.active = true;
    let directory = tempfile::tempdir().unwrap();
    app.export(directory.path().to_owned());
    assert!(app.export_job.receiver.is_none());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

/// A source that asks recovery to stop while its first block is being read.
struct StopsDuringFirstRead {
    data: std::io::Cursor<Vec<u8>>,
    stop: Arc<AtomicBool>,
}
impl std::io::Read for StopsDuringFirstRead {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.stop.store(true, Ordering::Relaxed);
        self.data.read(buffer)
    }
}
impl std::io::Seek for StopsDuringFirstRead {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        self.data.seek(position)
    }
}

#[test]
fn stop_recovery_interrupts_a_large_file_and_leaves_nothing_behind() {
    use std::io::{Read, Seek};
    let size = 4 << 20;
    let stop = Arc::new(AtomicBool::new(false));
    let mut input = StoppableReader {
        inner: StopsDuringFirstRead {
            data: std::io::Cursor::new(vec![b'x'; size]),
            stop: Arc::clone(&stop),
        },
        stop: Arc::clone(&stop),
    };
    let file = Found {
        offset: 0,
        size: size as u64,
        kind: "bin",
        selected: true,
        validation: reclaim::Validation::Unverified,
        original_name: Some("large.bin".into()),
        resident_data: None,
        ntfs: None,
        extents: None,
    };
    let directory = tempfile::tempdir().unwrap();
    reclaim::recover_unique(&mut input, directory.path(), &file, 1).unwrap_err();
    assert!(stop.load(Ordering::Relaxed));
    // Neither the file nor its private temporary file is left in the folder.
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    // The wrapper only refuses reads; seeking is unaffected.
    assert_eq!(input.seek(std::io::SeekFrom::Start(0)).unwrap(), 0);
    input.read(&mut [0; 4]).unwrap_err();
}
