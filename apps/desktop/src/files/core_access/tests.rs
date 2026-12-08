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

/// A writer that accepts `at_most` bytes per call, as a full pipe does, and
/// fails once `fail_after` bytes were accepted.
struct Partial {
    accepted: Vec<u8>,
    at_most: usize,
    fail_after: Option<(usize, std::io::ErrorKind)>,
}

impl Partial {
    fn new(at_most: usize, fail_after: Option<(usize, std::io::ErrorKind)>) -> Self {
        Self {
            accepted: Vec::new(),
            at_most,
            fail_after,
        }
    }
}

impl std::io::Write for Partial {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some((limit, kind)) = self.fail_after
            && self.accepted.len() >= limit
        {
            return Err(std::io::Error::new(kind, "injected write failure"));
        }
        let room = self.at_most.max(1).min(buf.len());
        self.accepted.extend_from_slice(&buf[..room]);
        Ok(room)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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

#[test]
fn a_writer_that_takes_a_few_bytes_at_a_time_still_gets_every_byte() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = payload(100_000);
    let (path, resource) = archive_with(temp.path(), "movie.rpf", &bytes);
    let core = CoreAccess::new(None);
    let cancel = AtomicBool::new(false);
    let (archive, entry) = core.resolve(&path, &resource, &cancel).unwrap();
    // Seven bytes a call is what a full pipe does; the copy must keep going
    // until the entry is complete rather than treat a short write as failure.
    let mut writer = Partial::new(7, None);
    let copied = spool_entry(&mut writer, &archive, &entry, &|_| {}, &cancel).unwrap();
    assert_eq!(copied, bytes.len() as u64);
    assert_eq!(writer.accepted, bytes);
}

#[test]
fn a_write_error_stops_the_copy_and_is_reported() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = payload(200_000);
    let (path, resource) = archive_with(temp.path(), "movie.rpf", &bytes);
    let core = CoreAccess::new(None);
    let cancel = AtomicBool::new(false);
    let (archive, entry) = core.resolve(&path, &resource, &cancel).unwrap();
    for kind in [
        std::io::ErrorKind::WriteZero,
        std::io::ErrorKind::BrokenPipe,
        std::io::ErrorKind::Other,
    ] {
        let mut writer = Partial::new(usize::MAX, Some((70_000, kind)));
        let reason = spool_entry(&mut writer, &archive, &entry, &|_| {}, &cancel).unwrap_err();
        let text = reason.to_string();
        assert!(
            text.contains("cannot write output"),
            "a write failure must name the write, not the decode: {text}"
        );
        assert!(
            writer.accepted.len() < bytes.len(),
            "the copy must stop at the failure ({kind:?})"
        );
        assert!(writer.accepted.starts_with(&bytes[..writer.accepted.len()]));
    }
}

#[test]
fn a_cancel_stops_the_copy_within_one_step() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = payload(4_000_000);
    let (path, resource) = archive_with(temp.path(), "movie.rpf", &bytes);
    let core = CoreAccess::new(None);
    let flag = AtomicBool::new(false);
    let (archive, entry) = core.resolve(&path, &resource, &flag).unwrap();
    let mut writer = std::io::sink();
    let cancelled_at = std::cell::Cell::new(None);
    let started = std::time::Instant::now();
    let reason = spool_entry(
        &mut writer,
        &archive,
        &entry,
        &|_| {
            if cancelled_at.get().is_none() {
                cancelled_at.set(Some(std::time::Instant::now()));
                flag.store(true, Ordering::Relaxed);
            }
        },
        &flag,
    )
    .unwrap_err();
    let observed = cancelled_at
        .get()
        .expect("the copy reported progress before the cancel")
        .elapsed();
    assert!(
        reason.to_string().contains("cancel"),
        "the copy must report the cancel: {reason}"
    );
    // One 64 KiB read and one write, not the rest of a 4 MB entry.
    assert!(
        observed < std::time::Duration::from_millis(500),
        "the copy took {observed:?} to notice the cancel"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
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

    // A spool that fails must close its temporary file too.
    let broken = temp.path().join("broken.rpf");
    fs::write(&broken, native_rpf(&[spec(&bytes, 1)])).unwrap();
    let len = fs::metadata(&broken).unwrap().len();
    let file = fs::OpenOptions::new().write(true).open(&broken).unwrap();
    file.set_len(len - 4_000).unwrap();
    drop(file);
    let entries = files::list(&broken).unwrap();
    let resource = entries[0].resource.clone().expect("the entry has a path");
    let mut least = u32::MAX;
    for _ in 0..5 {
        let before = handles();
        for _ in 0..100 {
            assert!(core.spool(&broken, &resource, &cancel).is_err());
        }
        least = least.min(handles().saturating_sub(before));
    }
    assert!(
        least <= 32,
        "100 failed spools must not leave 100 files open; the closest round grew by {least}"
    );
}
