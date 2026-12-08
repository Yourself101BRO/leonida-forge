//! Spooling tests on synthetic archives with an unencrypted table of
//! contents.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::files;
use crate::files::toc::tests::{native_rpf, spec};

/// Bytes whose values depend on their offset, so a shifted or truncated copy
/// cannot match.
fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

/// Writes a one-entry native archive holding `bytes` and returns its path with
/// the resource that names the entry, as the explorer has them.
fn archive_with(dir: &Path, name: &str, bytes: &[u8]) -> (PathBuf, Arc<ResourcePath>) {
    let path = dir.join(name);
    fs::write(&path, native_rpf(&[spec(bytes, 1)])).unwrap();
    let entries = files::list(&path).unwrap();
    assert_eq!(entries.len(), 1, "the fixture holds one entry");
    let resource = entries[0].resource.clone().expect("the entry has a path");
    (path, resource)
}

#[test]
fn the_spool_is_a_seekable_copy_of_the_entry() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = payload(200_000);
    let (path, resource) = archive_with(temp.path(), "movie.rpf", &bytes);
    let core = CoreAccess::new(None);
    let cancel = AtomicBool::new(false);
    let source = core.spool(&path, &resource, &cancel).unwrap();
    assert_eq!(source.len(), bytes.len() as u64);

    // Two clones read from different places at once without disturbing each
    // other, which is what the audio producer and the picture need.
    let mut first = source.clone();
    let mut second = source.clone();
    first.seek(SeekFrom::Start(70_000)).unwrap();
    second.seek(SeekFrom::Start(199_000)).unwrap();
    let mut window = [0u8; 1_024];
    first.read_exact(&mut window).unwrap();
    assert_eq!(window, bytes[70_000..71_024]);
    let mut tail = [0u8; 1_000];
    second.read_exact(&mut tail).unwrap();
    assert_eq!(tail, bytes[199_000..]);
    first.read_exact(&mut window).unwrap();
    assert_eq!(window, bytes[71_024..72_048]);
}

#[test]
fn a_spool_cancelled_before_it_starts_returns_no_source() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = payload(64_000);
    let (path, resource) = archive_with(temp.path(), "movie.rpf", &bytes);
    let core = CoreAccess::new(None);
    let cancel = AtomicBool::new(true);
    let reason = core.spool(&path, &resource, &cancel).unwrap_err();
    assert!(
        reason.to_string().contains("cancel"),
        "a cancelled spool must say so: {reason}"
    );
}

#[test]
fn a_cancel_between_two_copy_steps_stops_before_the_last_read() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = payload(300_000);
    let (path, resource) = archive_with(temp.path(), "movie.rpf", &bytes);
    let core = CoreAccess::new(None);
    let flag = AtomicBool::new(false);
    let (archive, entry) = core.resolve(&path, &resource, &flag).unwrap();

    let mut partial = tempfile::tempfile().unwrap();
    let steps = std::cell::Cell::new(0u64);
    let reason = spool_entry(
        &mut partial,
        &archive,
        &entry,
        &|_| {
            steps.set(steps.get() + 1);
            flag.store(true, Ordering::Relaxed);
        },
        &flag,
    )
    .unwrap_err();
    assert!(
        reason.to_string().contains("cancel"),
        "the copy must report the cancel: {reason}"
    );
    assert!(steps.get() >= 1, "the copy reported its progress");
    let partial_len = partial.metadata().unwrap().len();
    assert!(
        partial_len < bytes.len() as u64,
        "a cancelled copy stops early ({partial_len} bytes)"
    );

    // The same entry, copied again without a cancel, holds every byte.
    let mut file = tempfile::tempfile().unwrap();
    let clean = AtomicBool::new(false);
    let copied = spool_entry(&mut file, &archive, &entry, &|_| {}, &clean).unwrap();
    assert_eq!(copied, bytes.len() as u64);
    let mut back = Vec::new();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_to_end(&mut back).unwrap();
    assert_eq!(back, bytes);
}

#[test]
fn a_payload_cut_short_is_an_error_not_a_short_movie() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = payload(50_000);
    let (path, resource) = archive_with(temp.path(), "movie.rpf", &bytes);
    let core = CoreAccess::new(None);
    let full = fs::metadata(&path).unwrap().len();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(full - 4_000).unwrap();
    drop(file);
    let cancel = AtomicBool::new(false);
    assert!(
        core.spool(&path, &resource, &cancel).is_err(),
        "a payload the file does not hold must fail"
    );
}

#[cfg(windows)]
#[test]
fn repeated_spools_close_their_temporary_files() {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    fn handles() -> u32 {
        let mut count = 0u32;
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.unwrap();
        count
    }

    let temp = tempfile::tempdir().unwrap();
    let bytes = payload(300_000);
    let (path, resource) = archive_with(temp.path(), "movie.rpf", &bytes);
    let core = CoreAccess::new(None);
    let cancel = AtomicBool::new(false);
    // One warm-up spool opens whatever the first one needs.
    drop(core.spool(&path, &resource, &cancel).unwrap());
    // Other tests in this process open files at the same time, so the growth is
    // measured several times: a leak grows by the whole batch every round, and
    // the least noisy round shows whether it did.
    let mut least = u32::MAX;
    for _ in 0..5 {
        let before = handles();
        for _ in 0..100 {
            let source = core.spool(&path, &resource, &cancel).unwrap();
            assert_eq!(source.len(), bytes.len() as u64);
        }
        least = least.min(handles().saturating_sub(before));
    }
    assert!(
        least <= 32,
        "100 spools must not leave 100 files open; the closest round grew by {least}"
    );
}
