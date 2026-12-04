use crate::Error;
use crate::env::WritableFile;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// The size of the in-process write buffer. LevelDB uses the same 64 KB: large
/// enough that a table's many small appends become a few big writes.
const BUFFER_SIZE: usize = 64 * 1024;

/// A file on disk that is written once, sequentially, from start to finish.
///
/// Appends go into a 64 KB buffer and reach the operating system when the buffer
/// fills, or on [`flush`](WritableFile::flush), [`sync`](WritableFile::sync) or
/// [`close`](WritableFile::close). Only `sync` makes the bytes durable. See
/// [`WritableFile`] for the three stages.
///
/// Dropping the file without closing it flushes what it can, but the error, if
/// any, is lost. Always call `close` and check its result.
pub struct PosixWritableFile {
    writer: BufWriter<File>,
    path: PathBuf,
}

impl PosixWritableFile {
    /// Creates the file at `path`, replacing any file already there.
    ///
    /// # Errors
    /// [`Error::NotFound`] if the directory does not exist, [`Error::Io`] for
    /// any other failure to create it.
    pub fn create(path: impl AsRef<Path>) -> crate::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::create(&path)
            .map_err(|e| Error::io(format!("creating {}", path.display()), e))?;
        Ok(Self {
            writer: BufWriter::with_capacity(BUFFER_SIZE, file),
            path,
        })
    }

    fn io_error(&self, what: &str, e: std::io::Error) -> Error {
        Error::io(format!("{what} {}", self.path.display()), e)
    }
}

impl WritableFile for PosixWritableFile {
    fn append(&mut self, data: &[u8]) -> crate::Result<()> {
        self.writer
            .write_all(data)
            .map_err(|e| self.io_error("writing", e))
    }

    fn flush(&mut self) -> crate::Result<()> {
        self.writer
            .flush()
            .map_err(|e| self.io_error("flushing", e))
    }

    fn sync(&mut self) -> crate::Result<()> {
        // `fsync` only covers what the operating system already has, so the
        // buffer has to go first.
        self.flush()?;
        self.writer
            .get_ref()
            .sync_all()
            .map_err(|e| self.io_error("syncing", e))
    }

    fn close(mut self: Box<Self>) -> crate::Result<()> {
        // Like LevelDB, this flushes but does not sync. Dropping `self` closes
        // the descriptor.
        self.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::RandomAccessFile;
    use crate::env::file::posix::posix_random_access_file::PosixRandomAccessFile;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    /// A path in the system temp directory, removed when dropped.
    struct TempPath(PathBuf);

    impl TempPath {
        fn new() -> TempPath {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let name = format!(
                "rustydb-posix-w-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            );
            TempPath(std::env::temp_dir().join(name))
        }

        fn create(&self) -> PosixWritableFile {
            PosixWritableFile::create(&self.0).unwrap()
        }

        fn contents(&self) -> Vec<u8> {
            std::fs::read(&self.0).unwrap()
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn a_new_file_exists_and_is_empty() {
        let t = TempPath::new();
        let _f = t.create();
        assert!(t.contents().is_empty());
    }

    #[test]
    fn appends_accumulate_in_order() {
        let t = TempPath::new();
        let mut f = t.create();
        f.append(b"hello").unwrap();
        f.append(b", ").unwrap();
        f.append(b"world").unwrap();
        Box::new(f).close().unwrap();
        assert_eq!(t.contents(), b"hello, world");
    }

    #[test]
    fn small_appends_are_buffered_until_flush() {
        let t = TempPath::new();
        let mut f = t.create();
        f.append(b"abc").unwrap();
        assert!(
            t.contents().is_empty(),
            "a small append should stay in the buffer"
        );
        f.flush().unwrap();
        assert_eq!(t.contents(), b"abc");
        f.append(b"def").unwrap();
        assert_eq!(t.contents(), b"abc");
        f.flush().unwrap();
        assert_eq!(t.contents(), b"abcdef");
    }

    #[test]
    fn sync_pushes_buffered_bytes_out() {
        let t = TempPath::new();
        let mut f = t.create();
        f.append(b"abc").unwrap();
        f.sync().unwrap();
        assert_eq!(t.contents(), b"abc");
        f.append(b"def").unwrap();
        f.sync().unwrap();
        f.sync().unwrap();
        assert_eq!(t.contents(), b"abcdef");
    }

    #[test]
    fn close_flushes_what_is_buffered() {
        let t = TempPath::new();
        let mut f = t.create();
        f.append(b"abc").unwrap();
        Box::new(f).close().unwrap();
        assert_eq!(t.contents(), b"abc");
    }

    #[test]
    fn closing_an_empty_file_succeeds_and_leaves_an_empty_file() {
        let t = TempPath::new();
        Box::new(t.create()).close().unwrap();
        assert!(t.contents().is_empty());
    }

    #[test]
    fn dropping_without_close_still_writes_the_bytes() {
        let t = TempPath::new();
        let mut f = t.create();
        f.append(b"abc").unwrap();
        drop(f);
        assert_eq!(t.contents(), b"abc");
    }

    #[test]
    fn an_empty_append_changes_nothing() {
        let t = TempPath::new();
        let mut f = t.create();
        f.append(b"").unwrap();
        f.append(b"x").unwrap();
        f.append(b"").unwrap();
        Box::new(f).close().unwrap();
        assert_eq!(t.contents(), b"x");
    }

    #[test]
    fn appends_keep_arbitrary_bytes() {
        let t = TempPath::new();
        let mut f = t.create();
        let all: Vec<u8> = (0..=255u8).collect();
        f.append(&all).unwrap();
        f.append(&[0, 0, 0]).unwrap();
        Box::new(f).close().unwrap();
        let mut expected = all;
        expected.extend_from_slice(&[0, 0, 0]);
        assert_eq!(t.contents(), expected);
    }

    #[test]
    fn appends_larger_than_the_buffer_are_kept_whole() {
        let t = TempPath::new();
        let mut f = t.create();
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        f.append(&big).unwrap();
        f.append(b"tail").unwrap();
        Box::new(f).close().unwrap();
        let mut expected = big;
        expected.extend_from_slice(b"tail");
        assert_eq!(t.contents(), expected);
    }

    #[test]
    fn many_small_appends_cross_the_buffer_boundary_correctly() {
        let t = TempPath::new();
        let mut f = t.create();
        let mut expected = Vec::new();
        for i in 0..50_000u32 {
            let piece = format!("{i},");
            f.append(piece.as_bytes()).unwrap();
            expected.extend_from_slice(piece.as_bytes());
        }
        Box::new(f).close().unwrap();
        assert_eq!(t.contents(), expected);
    }

    #[test]
    fn create_replaces_an_existing_file() {
        let t = TempPath::new();
        std::fs::write(&t.0, b"old contents that are longer").unwrap();
        let mut f = t.create();
        f.append(b"new").unwrap();
        Box::new(f).close().unwrap();
        assert_eq!(t.contents(), b"new");
    }

    #[test]
    fn creating_in_a_missing_directory_is_not_found() {
        let e = PosixWritableFile::create("/definitely/not/a/real/dir/rustydb")
            .err()
            .unwrap();
        assert!(e.is_not_found(), "{e}");
        assert!(
            e.to_string().contains("/definitely/not/a/real/dir/rustydb"),
            "{e}"
        );
    }

    #[test]
    fn writes_after_flush_and_sync_continue_where_they_left_off() {
        let t = TempPath::new();
        let mut f = t.create();
        f.append(b"ab").unwrap();
        f.flush().unwrap();
        f.append(b"cd").unwrap();
        f.sync().unwrap();
        f.append(b"ef").unwrap();
        Box::new(f).close().unwrap();
        assert_eq!(t.contents(), b"abcdef");
    }

    #[test]
    fn works_as_a_boxed_trait_object() {
        let t = TempPath::new();
        let mut f: Box<dyn WritableFile> = Box::new(t.create());
        f.append(b"table ").unwrap();
        f.append(b"bytes").unwrap();
        f.sync().unwrap();
        f.close().unwrap();
        assert_eq!(t.contents(), b"table bytes");
    }

    #[test]
    fn a_file_can_move_to_another_thread_and_be_written_there() {
        let t = TempPath::new();
        let mut f: Box<dyn WritableFile> = Box::new(t.create());
        thread::spawn(move || {
            for i in 0..100u8 {
                f.append(&[i]).unwrap();
            }
            f.close().unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(t.contents(), (0..100u8).collect::<Vec<_>>());
    }

    #[test]
    fn what_was_written_reads_back_through_posix_random_access_file() {
        let t = TempPath::new();
        let mut f = t.create();
        f.append(b"0123456789").unwrap();
        Box::new(f).close().unwrap();
        let r = PosixRandomAccessFile::open(&t.0).unwrap();
        assert_eq!(r.size(), 10);
        let mut buf = [0u8; 4];
        assert_eq!(r.read_at(3, &mut buf).unwrap(), 4);
        assert_eq!(&buf, b"3456");
        assert_eq!(r.read_at(8, &mut buf).unwrap(), 2);
        assert_eq!(r.read_at(10, &mut buf).unwrap(), 0);
    }

    #[test]
    fn is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<PosixWritableFile>();
    }

    /// The real thing: build a table into a file on disk, open it again from
    /// that file, and look things up and scan it.
    #[test]
    fn a_table_round_trips_through_a_file_on_disk() {
        use crate::iterator::traits::Cursor;
        use crate::table::options::TableOptions;
        use crate::table::table::Table;
        use crate::table::table_builder::TableBuilder;
        use std::sync::Arc;

        let t = TempPath::new();
        let mut o = TableOptions::default();
        o.block_size = 512;

        let entries: Vec<(Vec<u8>, Vec<u8>)> = (0..2_000)
            .map(|i| {
                (
                    format!("key-{i:06}").into_bytes(),
                    format!("value-{i}").into_bytes(),
                )
            })
            .collect();

        let mut tb = TableBuilder::new(o.clone(), Box::new(t.create())).unwrap();
        for (k, v) in &entries {
            tb.add(k, v).unwrap();
        }
        let size = tb.finish().unwrap();
        assert_eq!(std::fs::metadata(&t.0).unwrap().len(), size);

        let file = PosixRandomAccessFile::open(&t.0).unwrap();
        assert_eq!(file.size(), size);
        let table = Arc::new(Table::open(o, Arc::new(file), size).unwrap());

        for i in (0..2_000).step_by(37) {
            assert_eq!(
                table.get(&entries[i].0).unwrap(),
                Some(entries[i].1.clone())
            );
        }
        assert_eq!(table.get(b"key-999999").unwrap(), None);
        assert_eq!(table.get(b"absent").unwrap(), None);

        let mut it = table.iter();
        it.seek_to_first();
        let mut n = 0;
        while it.valid() {
            assert_eq!(it.key(), entries[n].0.as_slice());
            assert_eq!(it.value(), entries[n].1.as_slice());
            n += 1;
            it.next();
        }
        assert_eq!(n, entries.len());
    }
}
