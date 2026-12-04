use crate::comparator::bytewise::BytewiseComparator;
use crate::env::RandomAccessFile;
use crate::error::Result;
use crate::iterator::traits::Cursor;
use crate::table::block::block::{Block, BlockIter};
use crate::table::filter_block::filter_meta_key;
use crate::table::filter_block::reader::FilterBlockReader;
use crate::table::format::{BlockHandle, Footer, read_block};
use crate::table::options::{BlockCacheKey, TableOptions};
use crate::table::two_level_iterator::TwoLevelIterator;
use std::cmp::Ordering;
use std::sync::Arc;

/// An open, immutable table (SSTable): the reading side of
/// [`TableBuilder`](super::table_builder::TableBuilder).
///
/// Opening a table reads only the small parts that every lookup needs: the
/// footer, the index block and, if a filter policy is configured, the filter
/// block. Data blocks are read one at a time, when a lookup needs them.
///
/// # Looking up a key
/// ```text
/// get(key)
///   1. index.seek(key)                 first data block whose separator >= key
///        none                          -> Ok(None): key is above every block
///   2. filter.key_may_match(handle.offset, key)
///        false                         -> Ok(None): no disk read at all
///   3. read the data block, seek(key)
///        key found                     -> Ok(Some(value))
///        otherwise                     -> Ok(None)
/// ```
/// The filter is checked after the index, because it is addressed by the block's
/// offset (see [`FilterBlockReader`]). A missing key therefore costs one search
/// of the in-memory index and one filter probe, and usually no I/O.
///
/// # What it needs from the caller
/// - **The comparator.** It must be the one the table was written with. The
///   table file does not record the comparator's name (the database's manifest
///   does), so a table opened with another ordering is not detected here, and
///   lookups on it return wrong answers without an error.
/// - **The file size.** A [`RandomAccessFile`] has no length, and the footer is
///   found from the end of the file.
/// - **The filter policy, if any.** A filter is used only if the options name a
///   policy and the table has a filter written under the same name. A table
///   written with a filter and opened without a policy (or with another one)
///   simply skips the filter.
///
/// # Threads
/// A `Table` is immutable once opened and every method takes `&self`, so it is
/// meant to be shared as `Arc<Table>` by any number of readers. Reads use
/// offset-based I/O, so they do not interfere.
///
/// # Not here yet
/// A block cache (data blocks are re-read and re-parsed on every lookup), and an
/// iterator over the whole table. The iterator is built from `index_iter` and
/// `read_data_block`, which are the two pieces it needs.
pub struct Table {
    opts: TableOptions,
    file: Arc<dyn RandomAccessFile>,
    /// The index block: one entry per data block, mapping a separator key to the
    /// block's [`BlockHandle`]. Kept in memory for the life of the table.
    index_block: Arc<Block>,
    /// `None` if the options have no filter policy, or the table has no filter
    /// for it, or the filter block could not be read.
    filter: Option<FilterBlockReader>,
    cache_id: u64,
}

impl Table {
    /// Opens the table stored in the first `file_size` bytes of `file`.
    ///
    /// ```text
    /// 1. read the footer                      (the last 40 bytes)
    /// 2. read the index block                 -> Block::new
    /// 3. if a filter policy is configured:
    ///      read the meta-index block, look up "filter.<policy name>",
    ///      read the filter block it points to -> FilterBlockReader::new
    /// ```
    /// Checksums are verified while reading if `opts.verify_checksums` is set.
    ///
    /// The index is required, and a damaged one fails the open. The filter is
    /// an optimization, so a problem in step 3 (a damaged or unreadable
    /// meta-index or filter block, an undecodable handle) does not fail the
    /// open: the table is opened with no filter, and lookups are just slower.
    /// This matches LevelDB, which ignores errors in the meta blocks.
    ///
    /// # Errors
    /// - [`Error::Corruption`](crate::Error::Corruption) if the file is too
    ///   short to hold a footer, the footer's magic number is wrong, or the
    ///   index block fails its checksum or does not parse.
    /// - [`Error::Io`](crate::Error::Io) if reading the footer or the index
    ///   fails.
    pub fn open(
        opts: TableOptions,
        file: Arc<dyn RandomAccessFile>,
        file_size: u64,
    ) -> Result<Table> {
        let footer = Footer::read_from(file.as_ref(), file_size)?;

        let index_bytes = read_block(file.as_ref(), footer.index_handle, opts.verify_checksums)?;
        let index_block = Arc::new(Block::new(index_bytes)?);

        // Best effort: a problem here means no filter, not a failed open.
        let filter = Self::read_filter(&opts, file.as_ref(), footer.metaindex_handle);
        let mut cache_id = 0u64;
        if let Some(cache) = &opts.block_cache {
            cache_id = cache.new_id();
        }

        Ok(Table {
            opts,
            file,
            index_block,
            filter,
            cache_id,
        })
    }

    /// Returns the value stored under exactly `key`, or `None` if the table has
    /// no such key.
    ///
    /// At most one data block is read, and none if the index or the filter shows
    /// that the key cannot be there. The value is copied out of the block. A
    /// borrowed value needs the block to be kept alive, which comes with the
    /// block cache.
    ///
    /// # Errors
    /// - [`Error::Corruption`](crate::Error::Corruption) if the data block fails
    ///   its checksum or does not parse, or the index holds a handle that cannot
    ///   be decoded.
    /// - [`Error::Io`](crate::Error::Io) if reading the block fails.
    ///
    /// A key that is simply absent is `Ok(None)`, not an error.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // find correct block from index
        let mut index_iter = self.index_iter();
        index_iter.seek(key);

        if !index_iter.valid() {
            index_iter.status()?;
            return Ok(None);
        }

        let block_handle = BlockHandle::decode_from(&mut index_iter.value())?;

        if let Some(filter_block_reader) = self.filter.as_ref()
            && !filter_block_reader.key_may_match(block_handle.offset, key)
        {
            return Ok(None);
        }

        let block = self.read_data_block(block_handle)?;

        let mut block_iter = block.iter(Arc::clone(&self.opts.comparator));
        block_iter.seek(key);

        if !block_iter.valid() {
            block_iter.status()?;
            return Ok(None);
        }
        if self.opts.comparator.compare(block_iter.key(), key) == Ordering::Equal {
            Ok(Some(block_iter.value().to_vec()))
        } else {
            Ok(None)
        }
    }

    /// Reads and parses the data block that `handle` points at.
    ///
    /// This is the one place a data block enters memory, so the block cache will
    /// go here. `get` and the table iterator both use it.
    ///
    /// # Errors
    /// [`Error::Corruption`](crate::Error::Corruption) or
    /// [`Error::Io`](crate::Error::Io), as for [`read_block`](crate::table::format::read_block),
    /// and `Corruption` if the bytes do not form a valid block.
    pub(crate) fn read_data_block(&self, handle: BlockHandle) -> Result<Arc<Block>> {
        // try reading from cache, in case of miss read from file
        let block_cache_key = BlockCacheKey {
            cache_id: self.cache_id,
            offset: handle.offset,
        };
        if let Some(cache) = &self.opts.block_cache {
            let block = cache.get(&block_cache_key);
            if let Some(block) = block {
                return Ok(block);
            }
        }

        let block = Block::new(read_block(
            self.file.as_ref(),
            handle,
            self.opts.verify_checksums,
        )?)?;

        if self.opts.fill_cache && let Some(cache) = &self.opts.block_cache {
            let charge = block.size();
            Ok(cache.insert(block_cache_key, block, charge))
        } else {
            Ok(Arc::new(block))
        }
    }

    /// A cursor over the index block: each key is a separator, each value an
    /// encoded [`BlockHandle`]. It is the outer level of the table iterator.
    pub(crate) fn index_iter(&self) -> BlockIter {
        self.index_block.iter(Arc::clone(&self.opts.comparator))
    }

    /// The meta-index step of [`open`](Self::open), as a function of its own
    /// because it is best effort: every failure becomes `None`.
    ///
    /// The meta-index is read with bytewise order and not the table's
    /// comparator, because its keys are names (`filter.<policy name>`), the way
    /// `TableBuilder` wrote it.
    fn read_filter(
        opts: &TableOptions,
        file: &dyn RandomAccessFile,
        metaindex_handle: BlockHandle,
    ) -> Option<FilterBlockReader> {
        // No policy: return before reading anything, the meta-index is not needed.
        let policy = opts.filter_policy.as_ref()?;

        let meta_bytes = read_block(file, metaindex_handle, opts.verify_checksums).ok()?;
        let meta_block = Arc::new(Block::new(meta_bytes).ok()?);

        let key = filter_meta_key(policy.as_ref());
        let mut it = meta_block.iter(Arc::new(BytewiseComparator));
        it.seek(key.as_bytes());
        if !it.valid() || it.key() != key.as_bytes() {
            return None; // the table has no filter written under this policy's name
        }

        let mut value = it.value();
        let handle = BlockHandle::decode_from(&mut value).ok()?;
        let filter_bytes = read_block(file, handle, opts.verify_checksums).ok()?;
        Some(FilterBlockReader::new(Arc::clone(policy), filter_bytes))
    }

    /// A cursor over every entry of the table, in the comparator's order.
    pub fn iter(self: &Arc<Self>) -> TwoLevelIterator {
        TwoLevelIterator::new(Arc::clone(self))
    }

    /// The data block at `handle` as a cursor: `read_data_block` + `Block::iter`.
    pub(crate) fn data_iter(&self, handle: BlockHandle) -> Result<BlockIter> {
        let data_block = self.read_data_block(handle);

        data_block.map(|d| d.iter(self.opts.comparator.clone()))
    }

    /// Whether the table has a filter that lookups will consult. For tests and
    /// diagnostics.
    #[cfg(test)]
    pub(crate) fn has_filter(&self) -> bool {
        self.filter.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comparator::Comparator;
    use crate::env::file::mem::mem_random_access_file::MemRandomAccessFile;
    use crate::env::file::mem::mem_writable_file::MemWritableFile;
    use crate::error::Error;
    use crate::filter::traits::FilterPolicy;
    use crate::table::table_builder::TableBuilder;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

    /// A table is shared between threads as `Arc<Table>`, so it must be `Send`
    /// and `Sync`. This fails to compile if a field ever stops being so.
    #[allow(dead_code)]
    fn table_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Table>();
    }

    // ---------------------------------------------------------------- helpers

    type Entry = (Vec<u8>, Vec<u8>);

    fn key(i: usize) -> Vec<u8> {
        format!("key-{i:06}").into_bytes()
    }

    fn value(i: usize) -> Vec<u8> {
        format!("value-{i}").into_bytes()
    }

    /// `n` entries `key(0)..key(n)`, with `value(i)` for `key(i)`.
    fn entries(n: usize) -> Vec<Entry> {
        (0..n).map(|i| (key(i), value(i))).collect()
    }

    /// Small blocks, so a few hundred entries span many data blocks.
    fn opts(filter: bool) -> TableOptions {
        let mut o = TableOptions::default();
        o.block_size = 256;
        if !filter {
            o.filter_policy = None;
        }
        o
    }

    /// Writes `es` (already in the order of `o.comparator`) with `TableBuilder`.
    fn build(o: &TableOptions, es: &[Entry]) -> Vec<u8> {
        let data = Arc::new(Mutex::new(Vec::new()));
        let mut tb =
            TableBuilder::new(o.clone(), Box::new(MemWritableFile::new(Arc::clone(&data))))
                .unwrap();
        for (k, v) in es {
            tb.add(k, v).unwrap();
        }
        tb.finish().unwrap();
        let bytes = data.lock().unwrap().clone();
        bytes
    }

    fn try_open(o: TableOptions, bytes: Vec<u8>) -> Result<Table> {
        let size = bytes.len() as u64;
        Table::open(o, Arc::new(MemRandomAccessFile::new(bytes)), size)
    }

    fn open(o: TableOptions, bytes: Vec<u8>) -> Table {
        try_open(o, bytes).unwrap()
    }

    /// Builds a table of `n` entries and opens it with the same options.
    fn table(o: &TableOptions, n: usize) -> (Table, Vec<Entry>) {
        let es = entries(n);
        (open(o.clone(), build(o, &es)), es)
    }

    /// A file that counts how many reads it served.
    struct CountingFile {
        inner: MemRandomAccessFile,
        reads: Arc<AtomicUsize>,
    }

    impl RandomAccessFile for CountingFile {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            self.reads.fetch_add(1, AtomicOrdering::SeqCst);
            self.inner.read_at(offset, buf)
        }
    }

    /// Opens a table over a counting file. Returns it and the read counter.
    fn open_counting(o: TableOptions, bytes: Vec<u8>) -> (Table, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let size = bytes.len() as u64;
        let file = CountingFile {
            inner: MemRandomAccessFile::new(bytes),
            reads: Arc::clone(&reads),
        };
        (Table::open(o, Arc::new(file), size).unwrap(), reads)
    }

    /// A file whose reads start failing once `fail` is set.
    struct FlakyFile {
        inner: MemRandomAccessFile,
        fail: Arc<AtomicBool>,
    }

    impl RandomAccessFile for FlakyFile {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            if self.fail.load(AtomicOrdering::SeqCst) {
                return Err(Error::io(
                    "read",
                    std::io::Error::new(std::io::ErrorKind::Other, "injected failure"),
                ));
            }
            self.inner.read_at(offset, buf)
        }
    }

    struct Reverse;

    impl Comparator for Reverse {
        fn compare(&self, a: &[u8], b: &[u8]) -> Ordering {
            b.cmp(a)
        }
        fn name(&self) -> &'static str {
            "test.Reverse"
        }
    }

    /// Orders ASCII keys ignoring case, so different bytes can compare equal.
    struct NoCase;

    impl Comparator for NoCase {
        fn compare(&self, a: &[u8], b: &[u8]) -> Ordering {
            a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase())
        }
        fn name(&self) -> &'static str {
            "test.NoCase"
        }
    }

    /// Where the blocks of a table are, found with the format alone.
    struct Layout {
        first_data: BlockHandle,
        index: BlockHandle,
        metaindex: BlockHandle,
    }

    fn layout(bytes: &[u8]) -> Layout {
        let file = MemRandomAccessFile::new(bytes.to_vec());
        let footer = Footer::read_from(&file, bytes.len() as u64).unwrap();
        let index =
            Arc::new(Block::new(read_block(&file, footer.index_handle, true).unwrap()).unwrap());
        let mut it = index.iter(Arc::new(BytewiseComparator));
        it.seek_to_first();
        let mut v = it.value();
        Layout {
            first_data: BlockHandle::decode_from(&mut v).unwrap(),
            index: footer.index_handle,
            metaindex: footer.metaindex_handle,
        }
    }

    /// Overwrites the first entry of the block at `handle` with a length that
    /// cannot be valid, so the block parses but its first entry does not. Used
    /// with `verify_checksums = false`, to get past the checksum.
    fn malform_first_entry(bytes: &mut [u8], handle: BlockHandle) {
        bytes[handle.offset as usize + 1] = 0xFF;
        bytes[handle.offset as usize + 2] = 0x7F;
    }

    fn no_checksums(mut o: TableOptions) -> TableOptions {
        o.verify_checksums = false;
        o
    }

    // ------------------------------------------------------------------- open

    #[test]
    fn open_finds_the_filter_when_the_policy_matches() {
        let (t, _) = table(&opts(true), 500);
        assert!(t.has_filter());
    }

    #[test]
    fn open_without_a_policy_ignores_the_filter() {
        let bytes = build(&opts(true), &entries(500));
        let t = open(opts(false), bytes);
        assert!(!t.has_filter());
    }

    #[test]
    fn open_a_table_without_a_filter_has_none_even_with_a_policy() {
        let bytes = build(&opts(false), &entries(500));
        let t = open(opts(true), bytes);
        assert!(!t.has_filter());
    }

    /// A filter policy that matches everything, under a name of the caller's choice.
    struct NamedPolicy(&'static str);

    impl FilterPolicy for NamedPolicy {
        fn name(&self) -> &'static str {
            self.0
        }
        fn create_filter(&self, _keys: &[&[u8]], dst: &mut Vec<u8>) {
            dst.push(0);
        }
        fn key_may_match(&self, _key: &[u8], _filter: &[u8]) -> bool {
            true
        }
    }

    fn opts_with_policy(name: &'static str) -> TableOptions {
        let mut o = opts(true);
        o.filter_policy = Some(Arc::new(NamedPolicy(name)));
        o
    }

    #[test]
    fn open_ignores_a_filter_written_under_another_policy_name() {
        // "AAA" sorts before the Bloom policy's name, so a seek for it in the
        // meta-index lands on the Bloom entry: the name must be compared, not
        // just the position
        let bloom = build(&opts(true), &entries(500));
        assert!(!open(opts_with_policy("AAA"), bloom.clone()).has_filter());
        // and one that sorts after it finds nothing at all
        assert!(!open(opts_with_policy("ZZZ"), bloom).has_filter());
    }

    #[test]
    fn open_finds_a_filter_written_under_a_custom_policy_name() {
        let o = opts_with_policy("custom.policy");
        let (t, es) = table(&o, 500);
        assert!(t.has_filter());
        for (k, v) in &es {
            assert_eq!(t.get(k).unwrap().as_ref(), Some(v));
        }
        // the same table opened with Bloom has a filter it does not know
        let bytes = build(&o, &es);
        assert!(!open(opts(true), bytes).has_filter());
    }

    #[test]
    fn open_empty_table() {
        let (t, _) = table(&opts(true), 0);
        assert!(t.has_filter());
        assert_eq!(t.get(b"anything").unwrap(), None);
        assert!(!t.index_iter().valid());
    }

    #[test]
    fn open_with_a_reverse_comparator_finds_the_filter() {
        let mut o = opts(true);
        o.comparator = Arc::new(Reverse);
        let es: Vec<Entry> = (0..200).map(|i| (key(999 - i), value(i))).collect();
        let t = open(o.clone(), build(&o, &es));
        assert!(t.has_filter());
    }

    #[test]
    fn open_a_file_too_short_for_a_footer_is_corruption() {
        for len in [0usize, 1, 10, 39] {
            let err = try_open(opts(true), vec![0; len]).err().expect("must fail");
            assert!(err.is_corruption(), "len {len}: {err}");
        }
    }

    #[test]
    fn open_with_a_wrong_magic_number_is_corruption() {
        let mut bytes = build(&opts(true), &entries(100));
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        assert!(try_open(opts(true), bytes).err().unwrap().is_corruption());
    }

    #[test]
    fn open_with_a_damaged_index_block_is_corruption() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        bytes[l.index.offset as usize + 2] ^= 0xFF;
        assert!(try_open(opts(true), bytes).err().unwrap().is_corruption());
    }

    #[test]
    fn open_every_truncation_fails_without_panicking() {
        let full = build(&opts(true), &entries(200));
        for len in 0..full.len() {
            let truncated = full[..len].to_vec();
            let r = catch_unwind(AssertUnwindSafe(|| try_open(opts(true), truncated).is_ok()));
            assert_eq!(r.ok(), Some(false), "truncated to {len} bytes");
        }
    }

    #[test]
    fn open_a_damaged_metaindex_block_opens_without_a_filter() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        let end = (l.metaindex.offset + l.metaindex.size) as usize;
        // the restart count at the end of the block, now impossibly large
        bytes[end - 4..end].copy_from_slice(&u32::MAX.to_le_bytes());
        let t = open(opts(true), bytes);
        assert!(!t.has_filter());
        assert_eq!(t.get(&key(7)).unwrap(), Some(value(7)));
    }

    #[test]
    fn open_a_metaindex_with_a_bad_checksum_opens_without_a_filter() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        let end = (l.metaindex.offset + l.metaindex.size) as usize;
        bytes[end + 1] ^= 0xFF; // inside the 5-byte trailer
        assert!(!open(opts(true), bytes).has_filter());
    }

    #[test]
    fn open_a_damaged_filter_block_opens_without_a_filter() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        // the filter block ends just before the meta-index block
        bytes[l.metaindex.offset as usize - 10] ^= 0xFF;
        let t = open(opts(true), bytes);
        assert!(!t.has_filter());
        assert_eq!(t.get(&key(7)).unwrap(), Some(value(7)));
    }

    #[test]
    fn open_without_a_policy_never_needs_the_metaindex() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        let end = (l.metaindex.offset + l.metaindex.size) as usize;
        bytes[end - 4..end].copy_from_slice(&u32::MAX.to_le_bytes());
        let t = open(opts(false), bytes);
        assert_eq!(t.get(&key(7)).unwrap(), Some(value(7)));
    }

    #[test]
    fn open_reads_only_what_it_needs() {
        let with_filter = build(&opts(true), &entries(500));
        let without_filter = build(&opts(false), &entries(500));

        // footer + index
        let (_, reads) = open_counting(opts(false), with_filter.clone());
        assert_eq!(reads.load(AtomicOrdering::SeqCst), 2);
        // footer + index + meta-index + filter
        let (_, reads) = open_counting(opts(true), with_filter);
        assert_eq!(reads.load(AtomicOrdering::SeqCst), 4);
        // footer + index + meta-index (which has no entry for the policy)
        let (_, reads) = open_counting(opts(true), without_filter);
        assert_eq!(reads.load(AtomicOrdering::SeqCst), 3);
    }

    #[test]
    fn open_a_malformed_index_with_checksums_off_does_not_panic() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        malform_first_entry(&mut bytes, l.index);
        let size = bytes.len() as u64;
        let r = catch_unwind(AssertUnwindSafe(|| {
            Table::open(
                no_checksums(opts(true)),
                Arc::new(MemRandomAccessFile::new(bytes)),
                size,
            )
        }));
        assert!(r.is_ok());
    }

    // -------------------------------------------------------------------- get

    #[test]
    fn get_returns_every_stored_value() {
        for filter in [true, false] {
            let (t, es) = table(&opts(filter), 2000);
            for (k, v) in &es {
                assert_eq!(t.get(k).unwrap().as_ref(), Some(v), "filter {filter}");
            }
        }
    }

    #[test]
    fn get_absent_keys_are_none() {
        for filter in [true, false] {
            // only even keys are stored, so every odd key falls in a gap
            let o = opts(filter);
            let es: Vec<Entry> = (0..1000).map(|i| (key(i * 2), value(i))).collect();
            let t = open(o.clone(), build(&o, &es));
            for i in 0..1000 {
                assert_eq!(
                    t.get(&key(i * 2 + 1)).unwrap(),
                    None,
                    "filter {filter}, key {i}"
                );
            }
        }
    }

    #[test]
    fn get_keys_outside_the_stored_range_are_none() {
        for filter in [true, false] {
            let (t, _) = table(&opts(filter), 500);
            for k in [
                &b""[..],
                b"a",
                b"key-",
                b"key-0000000",
                b"key-000499x",
                b"zzz",
                b"\xff\xff",
            ] {
                assert_eq!(t.get(k).unwrap(), None, "filter {filter}, key {k:?}");
            }
        }
    }

    #[test]
    fn get_first_and_last_keys() {
        let (t, es) = table(&opts(true), 1000);
        assert_eq!(t.get(&es[0].0).unwrap().as_ref(), Some(&es[0].1));
        assert_eq!(t.get(&es[999].0).unwrap().as_ref(), Some(&es[999].1));
    }

    #[test]
    fn get_in_a_single_entry_table() {
        let o = opts(true);
        let t = open(o.clone(), build(&o, &[(b"k".to_vec(), b"v".to_vec())]));
        assert_eq!(t.get(b"k").unwrap(), Some(b"v".to_vec()));
        assert_eq!(t.get(b"j").unwrap(), None);
        assert_eq!(t.get(b"l").unwrap(), None);
    }

    #[test]
    fn get_the_empty_key_and_an_empty_value() {
        let o = opts(true);
        let es = vec![(vec![], b"empty key".to_vec()), (b"a".to_vec(), vec![])];
        let t = open(o.clone(), build(&o, &es));
        assert_eq!(t.get(b"").unwrap(), Some(b"empty key".to_vec()));
        assert_eq!(t.get(b"a").unwrap(), Some(vec![]));
    }

    #[test]
    fn get_with_a_reverse_comparator() {
        let mut o = opts(true);
        o.comparator = Arc::new(Reverse);
        // stored in descending byte order: that is ascending for `Reverse`
        let es: Vec<Entry> = (0..600).map(|i| (key(999_999 - i * 2), value(i))).collect();
        let t = open(o.clone(), build(&o, &es));
        for (k, v) in &es {
            assert_eq!(t.get(k).unwrap().as_ref(), Some(v));
        }
        for i in 0..600 {
            assert_eq!(t.get(&key(999_999 - i * 2 - 1)).unwrap(), None);
        }
    }

    #[test]
    fn get_uses_the_comparator_to_decide_equality() {
        let mut o = opts(false);
        o.comparator = Arc::new(NoCase);
        let es = vec![
            (b"apple".to_vec(), b"1".to_vec()),
            (b"banana".to_vec(), b"2".to_vec()),
        ];
        let t = open(o.clone(), build(&o, &es));
        assert_eq!(t.get(b"APPLE").unwrap(), Some(b"1".to_vec()));
        assert_eq!(t.get(b"Banana").unwrap(), Some(b"2".to_vec()));
        assert_eq!(t.get(b"cherry").unwrap(), None);
    }

    #[test]
    fn get_reads_exactly_one_block_for_a_present_key() {
        let o = opts(true);
        let (t, reads) = open_counting(o.clone(), build(&o, &entries(2000)));
        reads.store(0, AtomicOrdering::SeqCst);
        t.get(&key(1234)).unwrap();
        assert_eq!(reads.load(AtomicOrdering::SeqCst), 1);
    }

    #[test]
    fn get_a_key_above_every_block_reads_nothing() {
        let o = opts(false);
        let (t, reads) = open_counting(o.clone(), build(&o, &entries(500)));
        reads.store(0, AtomicOrdering::SeqCst);
        assert_eq!(t.get(b"zzz").unwrap(), None);
        assert_eq!(reads.load(AtomicOrdering::SeqCst), 0);
    }

    #[test]
    fn get_the_filter_spares_the_data_block_read_for_absent_keys() {
        let es: Vec<Entry> = (0..2000).map(|i| (key(i * 2), value(i))).collect();

        // without a filter every absent key inside the range costs one block read
        let o = opts(false);
        let (t, reads) = open_counting(o.clone(), build(&o, &es));
        reads.store(0, AtomicOrdering::SeqCst);
        for i in 0..1000 {
            assert_eq!(t.get(&key(i * 2 + 1)).unwrap(), None);
        }
        assert_eq!(reads.load(AtomicOrdering::SeqCst), 1000);

        // with one, a Bloom filter at 15 bits per key lets (almost) none through
        let o = opts(true);
        let (t, reads) = open_counting(o.clone(), build(&o, &es));
        reads.store(0, AtomicOrdering::SeqCst);
        for i in 0..1000 {
            assert_eq!(t.get(&key(i * 2 + 1)).unwrap(), None);
        }
        let false_positives = reads.load(AtomicOrdering::SeqCst);
        assert!(
            false_positives <= 20,
            "{false_positives} of 1000 absent keys read a block"
        );
    }

    #[test]
    fn get_a_present_key_is_never_hidden_by_the_filter() {
        let (t, es) = table(&opts(true), 3000);
        assert!(t.has_filter());
        for (k, v) in &es {
            assert_eq!(t.get(k).unwrap().as_ref(), Some(v));
        }
    }

    #[test]
    fn get_a_damaged_data_block_is_corruption() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        bytes[l.first_data.offset as usize + 5] ^= 0xFF;
        let t = open(opts(true), bytes);
        assert!(t.get(&key(0)).unwrap_err().is_corruption());
        // other blocks are unaffected
        assert_eq!(t.get(&key(499)).unwrap(), Some(value(499)));
    }

    #[test]
    fn get_a_malformed_data_entry_is_corruption_not_absent() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        malform_first_entry(&mut bytes, l.first_data);
        let t = open(no_checksums(opts(true)), bytes);
        assert!(t.get(&key(0)).unwrap_err().is_corruption());
    }

    #[test]
    fn get_a_malformed_index_entry_is_corruption_not_absent() {
        let mut bytes = build(&opts(true), &entries(500));
        let l = layout(&bytes);
        malform_first_entry(&mut bytes, l.index);
        let t = open(no_checksums(opts(true)), bytes);
        assert!(t.get(&key(3)).unwrap_err().is_corruption());
    }

    #[test]
    fn get_reports_a_failing_read_as_an_io_error() {
        let o = opts(false);
        let bytes = build(&o, &entries(500));
        let size = bytes.len() as u64;
        let fail = Arc::new(AtomicBool::new(false));
        let file = FlakyFile {
            inner: MemRandomAccessFile::new(bytes),
            fail: Arc::clone(&fail),
        };
        let t = Table::open(o, Arc::new(file), size).unwrap();
        assert_eq!(t.get(&key(10)).unwrap(), Some(value(10)));

        fail.store(true, AtomicOrdering::SeqCst);
        assert!(t.get(&key(10)).unwrap_err().is_io_error());

        // the failure is not remembered: the table works again once reads do
        fail.store(false, AtomicOrdering::SeqCst);
        assert_eq!(t.get(&key(10)).unwrap(), Some(value(10)));
    }

    #[test]
    fn get_never_panics_on_a_single_changed_byte_anywhere() {
        let es = entries(60);
        let base = build(&opts(true), &es);
        for pos in 0..base.len() {
            for byte in [0x00, 0x7F, 0xFF] {
                let mut damaged = base.clone();
                damaged[pos] = byte;
                let size = damaged.len() as u64;
                let r = catch_unwind(AssertUnwindSafe(|| {
                    let file = Arc::new(MemRandomAccessFile::new(damaged));
                    if let Ok(t) = Table::open(no_checksums(opts(true)), file, size) {
                        for (k, _) in es.iter().step_by(7) {
                            let _ = t.get(k);
                        }
                        let _ = t.get(b"zzz");
                    }
                }));
                assert!(r.is_ok(), "panic with byte {pos} set to {byte:#x}");
            }
        }
    }

    #[test]
    fn get_from_many_threads_at_once() {
        let (t, es) = table(&opts(true), 1500);
        let t = Arc::new(t);
        let es = Arc::new(es);
        let handles: Vec<_> = (0..4)
            .map(|n| {
                let (t, es) = (Arc::clone(&t), Arc::clone(&es));
                std::thread::spawn(move || {
                    // each thread walks the keys from a different starting point
                    for j in 0..es.len() {
                        let (k, v) = &es[(j + n * 300) % es.len()];
                        assert_eq!(t.get(k).unwrap().as_ref(), Some(v));
                        assert_eq!(t.get(&[k.as_slice(), b"!"].concat()).unwrap(), None);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    // ---------------------------------------------------------------- helpers

    #[test]
    fn the_index_and_data_block_helpers_cover_every_entry_in_order() {
        let (t, es) = table(&opts(true), 500);
        let mut index = t.index_iter();
        index.seek_to_first();

        let mut seen = Vec::new();
        let mut blocks = 0;
        while index.valid() {
            let mut v = index.value();
            let block = t
                .read_data_block(BlockHandle::decode_from(&mut v).unwrap())
                .unwrap();
            let mut it = block.iter(Arc::new(BytewiseComparator));
            it.seek_to_first();
            while it.valid() {
                seen.push((it.key().to_vec(), it.value().to_vec()));
                it.next();
            }
            it.status().unwrap();
            blocks += 1;
            index.next();
        }
        index.status().unwrap();

        assert!(blocks > 1, "the test needs a table with several blocks");
        assert_eq!(seen, es);
    }

    #[test]
    fn read_data_block_rejects_a_handle_past_the_end_of_the_file() {
        let (t, _) = table(&opts(true), 100);
        let bad = BlockHandle {
            offset: 1 << 40,
            size: 100,
        };
        assert!(t.read_data_block(bad).is_err());
    }

    #[test]
    fn read_data_block_rejects_an_absurd_size_without_allocating_it() {
        let (t, _) = table(&opts(true), 100);
        let bad = BlockHandle {
            offset: 0,
            size: u64::MAX / 2,
        };
        assert!(t.read_data_block(bad).err().unwrap().is_corruption());
    }

    #[test]
    fn index_iter_gives_independent_cursors() {
        let (t, _) = table(&opts(true), 500);
        let (mut a, mut b) = (t.index_iter(), t.index_iter());
        a.seek_to_first();
        b.seek_to_first();
        b.next();
        assert_ne!(a.key(), b.key());
        a.next();
        assert_eq!(a.key(), b.key());
    }

    #[test]
    fn has_filter_follows_the_options_and_the_table() {
        let with = build(&opts(true), &entries(10));
        let without = build(&opts(false), &entries(10));
        assert!(open(opts(true), with.clone()).has_filter());
        assert!(!open(opts(false), with).has_filter());
        assert!(!open(opts(true), without).has_filter());
    }
}
