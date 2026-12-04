use crate::Error;
use crate::env::RandomAccessFile;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

/// A read-only file on disk, read at explicit offsets with `pread`.
///
/// `pread` takes the offset as an argument and does not use or move a file
/// position, so any number of threads can read the same open file at once
/// without a lock. That is what lets one open table be shared as `Arc<Table>`.
///
/// The file is treated as immutable while it is open. Its size is read once, in
/// [`open`](Self::open), because [`Table::open`](crate::table::table::Table::open)
/// needs it to find the footer.
pub struct PosixRandomAccessFile {
    file: File,
    path: PathBuf,
    size: u64,
}

impl PosixRandomAccessFile {
    /// Opens the file at `path` for reading.
    ///
    /// # Errors
    /// [`Error::NotFound`] if there is no such file, [`Error::Io`] for any other
    /// failure to open it or read its size.
    pub fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file =
            File::open(&path).map_err(|e| Error::io(format!("opening {}", path.display()), e))?;
        let size = file
            .metadata()
            .map_err(|e| Error::io(format!("reading the size of {}", path.display()), e))?
            .len();
        Ok(Self { file, path, size })
    }

    /// The length of the file in bytes, as it was when the file was opened.
    pub fn size(&self) -> u64 {
        self.size
    }
}

impl RandomAccessFile for PosixRandomAccessFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> crate::Result<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            // `pread` takes a signed offset and fails with EINVAL above
            // `i64::MAX`. No file is that long, so such an offset is past the
            // end, and this also covers an overflowing `offset + done`.
            let at = match offset.checked_add(done as u64) {
                Some(at) if at <= i64::MAX as u64 => at,
                _ => break,
            };
            match self.file.read_at(&mut buf[done..], at) {
                Ok(0) => break, // end of file
                Ok(n) => done += n,
                // A signal arrived before any data was read: just try again.
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(Error::io(format!("reading {}", self.path.display()), e));
                }
            }
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    const TEN: &[u8] = b"0123456789";

    /// A file in the system temp directory, removed when dropped.
    struct TempFile(PathBuf);

    impl TempFile {
        fn with(contents: &[u8]) -> TempFile {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let name = format!(
                "rustydb-posix-ra-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            );
            let path = std::env::temp_dir().join(name);
            std::fs::write(&path, contents).unwrap();
            TempFile(path)
        }

        fn open(&self) -> PosixRandomAccessFile {
            PosixRandomAccessFile::open(&self.0).unwrap()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Reads `n` bytes at `offset` into a `#`-filled buffer, returning how many
    /// were read and the whole buffer.
    fn read(f: &dyn RandomAccessFile, offset: u64, n: usize) -> (usize, Vec<u8>) {
        let mut buf = vec![b'#'; n];
        let got = f.read_at(offset, &mut buf).unwrap();
        (got, buf)
    }

    #[test]
    fn reads_from_the_start_the_middle_and_the_end() {
        let t = TempFile::with(TEN);
        let f = t.open();
        assert_eq!(read(&f, 0, 4), (4, b"0123".to_vec()));
        assert_eq!(read(&f, 3, 4), (4, b"3456".to_vec()));
        assert_eq!(read(&f, 6, 4), (4, b"6789".to_vec()));
        assert_eq!(read(&f, 0, 10), (10, TEN.to_vec()));
    }

    #[test]
    fn a_read_running_past_the_end_is_short_and_leaves_the_rest_of_the_buffer_alone() {
        let t = TempFile::with(TEN);
        let f = t.open();
        assert_eq!(read(&f, 6, 8), (4, b"6789####".to_vec()));
        assert_eq!(read(&f, 9, 3), (1, b"9##".to_vec()));
    }

    #[test]
    fn reading_at_or_past_the_end_returns_zero() {
        let t = TempFile::with(TEN);
        let f = t.open();
        assert_eq!(read(&f, 10, 4), (0, b"####".to_vec()));
        assert_eq!(read(&f, 11, 4).0, 0);
        assert_eq!(read(&f, 1_000_000, 4).0, 0);
    }

    #[test]
    fn a_huge_offset_returns_zero_instead_of_failing() {
        let t = TempFile::with(TEN);
        let f = t.open();
        assert_eq!(read(&f, u64::MAX, 4).0, 0);
        assert_eq!(read(&f, u64::MAX - 1, 4).0, 0);
        assert_eq!(read(&f, i64::MAX as u64, 4).0, 0);
        assert_eq!(read(&f, i64::MAX as u64 + 1, 4).0, 0);
    }

    #[test]
    fn a_zero_length_buffer_reads_nothing() {
        let t = TempFile::with(TEN);
        let f = t.open();
        assert_eq!(read(&f, 3, 0).0, 0);
        assert_eq!(read(&f, 10, 0).0, 0);
        assert_eq!(read(&f, 99, 0).0, 0);
    }

    #[test]
    fn an_empty_file_always_reads_zero() {
        let t = TempFile::with(b"");
        let f = t.open();
        assert_eq!(f.size(), 0);
        assert_eq!(read(&f, 0, 4).0, 0);
        assert_eq!(read(&f, 5, 4).0, 0);
    }

    #[test]
    fn size_is_the_length_of_the_file() {
        assert_eq!(TempFile::with(TEN).open().size(), 10);
        assert_eq!(TempFile::with(&vec![7u8; 100_000]).open().size(), 100_000);
    }

    #[test]
    fn every_offset_and_length_matches_slicing_the_data() {
        let data: Vec<u8> = (0..40u8).collect();
        let t = TempFile::with(&data);
        let f = t.open();
        for offset in 0..=45u64 {
            for len in 0..=45usize {
                let (n, buf) = read(&f, offset, len);
                let start = (offset as usize).min(data.len());
                let end = (start + len).min(data.len());
                assert_eq!(n, end - start, "offset {offset}, len {len}");
                assert_eq!(&buf[..n], &data[start..end], "offset {offset}, len {len}");
                assert!(
                    buf[n..].iter().all(|&b| b == b'#'),
                    "offset {offset}, len {len}"
                );
            }
        }
    }

    #[test]
    fn a_large_read_is_filled_completely() {
        // bigger than any single pread is guaranteed to return
        let data: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
        let t = TempFile::with(&data);
        let f = t.open();
        let (n, buf) = read(&f, 1_000, 4_000_000);
        assert_eq!(n, 4_000_000);
        assert_eq!(buf, &data[1_000..4_001_000]);
        let (n, buf) = read(&f, 0, 6_000_000);
        assert_eq!(n, 5_000_000);
        assert_eq!(&buf[..n], &data[..]);
    }

    #[test]
    fn read_exact_fills_the_buffer_or_reports_corruption() {
        let t = TempFile::with(TEN);
        let f = t.open();
        let mut buf = [0u8; 4];
        f.read_exact_at(6, &mut buf).unwrap();
        assert_eq!(&buf, b"6789");
        let e = f.read_exact_at(7, &mut buf).unwrap_err();
        assert!(e.is_corruption(), "{e}");
        let e = f.read_exact_at(10, &mut buf).unwrap_err();
        assert!(e.is_corruption(), "{e}");
        f.read_exact_at(99, &mut []).unwrap();
    }

    #[test]
    fn opening_a_missing_file_is_not_found() {
        let e = PosixRandomAccessFile::open("/definitely/not/a/real/path/rustydb")
            .err()
            .unwrap();
        assert!(e.is_not_found(), "{e}");
    }

    #[test]
    fn the_error_names_the_path() {
        let e = PosixRandomAccessFile::open("/definitely/not/a/real/path/rustydb")
            .err()
            .unwrap();
        assert!(
            e.to_string()
                .contains("/definitely/not/a/real/path/rustydb"),
            "{e}"
        );
    }

    #[test]
    fn reading_a_directory_is_an_io_error_not_a_panic() {
        // opening a directory succeeds on Unix; reading from it fails
        let dir = std::env::temp_dir();
        if let Ok(f) = PosixRandomAccessFile::open(&dir) {
            let mut buf = [0u8; 4];
            let e = f.read_at(0, &mut buf).unwrap_err();
            assert!(e.is_io_error(), "{e}");
        }
    }

    #[test]
    fn the_file_can_be_removed_while_open() {
        let t = TempFile::with(TEN);
        let f = t.open();
        std::fs::remove_file(&t.0).unwrap();
        assert_eq!(read(&f, 2, 3), (3, b"234".to_vec())); // the open descriptor still works
    }

    #[test]
    fn works_as_a_trait_object_behind_an_arc() {
        let t = TempFile::with(TEN);
        let f: Arc<dyn RandomAccessFile> = Arc::new(t.open());
        assert_eq!(read(f.as_ref(), 2, 3), (3, b"234".to_vec()));
    }

    #[test]
    fn many_threads_can_read_the_same_file_at_once() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
        let t = TempFile::with(&data);
        let f: Arc<dyn RandomAccessFile> = Arc::new(t.open());
        let handles: Vec<_> = (0..8u64)
            .map(|k| {
                let f = Arc::clone(&f);
                let data = data.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 97];
                    for i in 0..2_000u64 {
                        let offset = (k * 7919 + i * 31) % 100_000;
                        let n = f.read_at(offset, &mut buf).unwrap();
                        let start = offset as usize;
                        assert_eq!(&buf[..n], &data[start..start + n]);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn is_send_and_sync() {
        fn assert_traits<T: Send + Sync>() {}
        assert_traits::<PosixRandomAccessFile>();
    }
}
