use crate::error::{Error, Result};
use crate::iterator::traits::Cursor;
use crate::table::block::block::BlockIter;
use crate::table::format::BlockHandle;
use crate::table::table::Table;
use std::sync::Arc;

pub struct TwoLevelIterator {
    table: Arc<Table>,
    index: BlockIter,
    data: Option<BlockIter>,
    data_offset: Option<u64>,
    status: Result<()>,
}

impl TwoLevelIterator {
    pub(crate) fn new(table: Arc<Table>) -> Self {
        TwoLevelIterator {
            table: Arc::clone(&table),
            index: table.index_iter(),
            data: None,
            data_offset: None,
            status: Ok(()),
        }
    }

    /// Opens the data block the index points at (none if the index is invalid).
    /// Does nothing if that block is already open. Callers then position `data`.
    fn set_data_block(&mut self) {
        if self.status.is_err() {
            return;
        }
        if let Some(Err(e)) = self.data.as_ref().map(|s| s.status()) {
            return self.fail(e);
        }
        if !self.index.valid() {
            self.data = None;
            self.data_offset = None;
            return;
        }

        let mut value = self.index.value();

        let handle = match BlockHandle::decode_from(&mut value) {
            Ok(h) => h,
            Err(e) => return self.fail(e),
        };

        if self.data_offset == Some(handle.offset) {
            return;
        }

        match self.table.data_iter(handle) {
            Ok(iter) => {
                self.data = Some(iter);
                self.data_offset = Some(handle.offset);
            }
            Err(e) => self.fail(e),
        }
    }

    /// After moving forward: while `data` is missing or exhausted and the index
    /// is valid, step the index, open its block, `seek_to_first`.
    fn skip_empty_forward(&mut self) {
        while self.status.is_ok() && self.index.valid() && !self.data_valid() {
            self.index.next();
            self.set_data_block();
            if let Some(data) = self.data.as_mut() {
                data.seek_to_first();
            }
        }
    }

    /// The same, backwards: `index.prev()`, open, `seek_to_last`.
    fn skip_empty_backward(&mut self) {
        while self.status.is_ok() && self.index.valid() && !self.data_valid() {
            self.index.prev();
            self.set_data_block();
            if let Some(data) = self.data.as_mut() {
                data.seek_to_last();
            }
        }
    }

    fn data_valid(&self) -> bool {
        self.data.as_ref().is_some_and(|d| d.valid())
    }

    fn fail(&mut self, e: Error) {
        if self.status.is_err() {
            return;
        }

        self.status = Err(e);
        self.data = None;
        self.data_offset = None;
    }
}

impl Cursor for TwoLevelIterator {
    fn valid(&self) -> bool {
        self.status.is_ok() && self.data_valid()
    }

    fn seek_to_first(&mut self) {
        self.index.seek_to_first();
        self.set_data_block();
        if let Some(data) = self.data.as_mut() {
            data.seek_to_first();
        }

        self.skip_empty_forward();
    }

    fn seek_to_last(&mut self) {
        self.index.seek_to_last();
        self.set_data_block();
        if let Some(data) = self.data.as_mut() {
            data.seek_to_last();
        }

        self.skip_empty_backward();
    }

    fn seek(&mut self, target: &[u8]) {
        self.index.seek(target);
        self.set_data_block();
        if let Some(data) = self.data.as_mut() {
            data.seek(target);
        }
        self.skip_empty_forward();
    }

    fn next(&mut self) {
        if let Some(data) = self.data.as_mut() {
            data.next();
        }
        self.skip_empty_forward();
    }

    fn prev(&mut self) {
        if let Some(data) = self.data.as_mut() {
            data.prev();
        }
        self.skip_empty_backward();
    }

    fn key(&self) -> &[u8] {
        self.data.as_ref().expect("key() on invalid iterator").key()
    }

    fn value(&self) -> &[u8] {
        self.data
            .as_ref()
            .expect("value() on invalid iterator")
            .value()
    }

    fn status(&self) -> Result<()> {
        self.status.clone()?;
        self.index.status()?;
        if let Some(data) = self.data.as_ref() {
            data.status()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comparator::Comparator;
    use crate::comparator::bytewise::BytewiseComparator;
    use crate::env::RandomAccessFile;
    use crate::env::file::mem::mem_random_access_file::MemRandomAccessFile;
    use crate::env::file::mem::mem_writable_file::MemWritableFile;
    use crate::table::options::TableOptions;
    use crate::table::table_builder::TableBuilder;
    use std::cmp::Ordering;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

    // ---------------------------------------------------------------- helpers

    type Entry = (Vec<u8>, Vec<u8>);

    /// Keys `gap` apart, so seeks can land between them.
    fn key(i: usize, gap: usize) -> Vec<u8> {
        format!("key-{:06}", i * gap).into_bytes()
    }

    /// `len` bytes or so, starting with the entry number.
    fn value(i: usize, len: usize) -> Vec<u8> {
        let mut v = format!("value-{i}-").repeat(len / 8 + 1).into_bytes();
        v.truncate(len.max(8));
        v
    }

    /// `n` entries with keys `gap` apart and values of about `value_len` bytes.
    fn entries(n: usize, gap: usize, value_len: usize) -> Vec<Entry> {
        (0..n).map(|i| (key(i, gap), value(i, value_len))).collect()
    }

    /// Small values, consecutive keys: many entries per block.
    fn dense(n: usize) -> Vec<Entry> {
        entries(n, 1, 10)
    }

    /// 300-byte values and keys 2000 apart. With 256-byte blocks that is one
    /// entry per block, and index separators get shortened to *above* a
    /// block's last key (`key-000000` / `key-002000` -> `key-001`).
    fn sparse(n: usize) -> Vec<Entry> {
        entries(n, 2000, 300)
    }

    fn opts(block_size: usize) -> TableOptions {
        let mut o = TableOptions::default();
        o.block_size = block_size;
        o.filter_policy = None;
        o
    }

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

    fn open_bytes(o: TableOptions, bytes: Vec<u8>) -> Arc<Table> {
        let size = bytes.len() as u64;
        Arc::new(Table::open(o, Arc::new(MemRandomAccessFile::new(bytes)), size).unwrap())
    }

    fn table(o: &TableOptions, es: &[Entry]) -> Arc<Table> {
        open_bytes(o.clone(), build(o, es))
    }

    /// A file that counts reads and can be made to fail.
    struct TestFile {
        inner: MemRandomAccessFile,
        reads: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }

    impl RandomAccessFile for TestFile {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            self.reads.fetch_add(1, AtomicOrdering::SeqCst);
            if self.fail.load(AtomicOrdering::SeqCst) {
                return Err(Error::io(
                    "read",
                    std::io::Error::new(std::io::ErrorKind::Other, "injected failure"),
                ));
            }
            self.inner.read_at(offset, buf)
        }
    }

    fn open_test_file(
        o: TableOptions,
        bytes: Vec<u8>,
    ) -> (Arc<Table>, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(false));
        let size = bytes.len() as u64;
        let file = TestFile {
            inner: MemRandomAccessFile::new(bytes),
            reads: Arc::clone(&reads),
            fail: Arc::clone(&fail),
        };
        let t = Table::open(o, Arc::new(file), size).unwrap();
        (Arc::new(t), reads, fail)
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

    /// The handle of every data block, in order, read from the index.
    fn block_handles(t: &Table) -> Vec<BlockHandle> {
        let mut it = t.index_iter();
        it.seek_to_first();
        let mut out = Vec::new();
        while it.valid() {
            let mut v = it.value();
            out.push(BlockHandle::decode_from(&mut v).unwrap());
            it.next();
        }
        out
    }

    fn collect_forward(it: &mut TwoLevelIterator) -> Vec<Entry> {
        let mut out = Vec::new();
        it.seek_to_first();
        while it.valid() {
            out.push((it.key().to_vec(), it.value().to_vec()));
            assert!(out.len() < 100_000, "forward scan does not terminate");
            it.next();
        }
        out
    }

    fn collect_backward(it: &mut TwoLevelIterator) -> Vec<Entry> {
        let mut out = Vec::new();
        it.seek_to_last();
        while it.valid() {
            out.push((it.key().to_vec(), it.value().to_vec()));
            assert!(out.len() < 100_000, "backward scan does not terminate");
            it.prev();
        }
        out.reverse();
        out
    }

    /// Compares scans entry by entry, so a failure names the first difference
    /// instead of printing two huge vectors.
    fn assert_entries(got: Vec<Entry>, want: &[Entry], what: &str) {
        let text = |e: &Entry| {
            format!(
                "{}={}",
                String::from_utf8_lossy(&e.0),
                String::from_utf8_lossy(&e.1[..e.1.len().min(12)])
            )
        };
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            assert_eq!(text(g), text(w), "{what}: entry {i}");
        }
        assert_eq!(got.len(), want.len(), "{what}: number of entries");
    }

    /// The first entry at or after `target` in the table's order.
    fn model_seek(es: &[Entry], cmp: &dyn Comparator, target: &[u8]) -> Option<usize> {
        es.iter()
            .position(|(k, _)| cmp.compare(k, target) != Ordering::Less)
    }

    fn assert_at(it: &TwoLevelIterator, es: &[Entry], want: Option<usize>, what: &str) {
        match want {
            None => assert!(!it.valid(), "{what}: expected invalid"),
            Some(i) => {
                assert!(it.valid(), "{what}: expected valid at entry {i}");
                assert_eq!(it.key(), es[i].0.as_slice(), "{what}: key");
                assert_eq!(it.value(), es[i].1.as_slice(), "{what}: value");
            }
        }
    }

    /// Tables that stress different shapes: many entries per block, a few,
    /// exactly one, and one with shortened separators.
    fn shapes() -> Vec<(&'static str, TableOptions, Vec<Entry>)> {
        vec![
            ("dense/4096", opts(4096), dense(500)),
            ("dense/256", opts(256), dense(500)),
            ("dense/32", opts(32), dense(200)),
            ("sparse/256", opts(256), sparse(60)),
            ("sparse/4096", opts(4096), sparse(60)),
        ]
    }

    // ------------------------------------------------------------ basic state

    #[test]
    fn a_new_iterator_is_not_valid_and_has_ok_status() {
        let t = table(&opts(256), &dense(100));
        let it = t.iter();
        assert!(!it.valid());
        assert!(it.status().is_ok());
    }

    #[test]
    fn an_empty_table_has_nothing_to_visit() {
        let t = table(&opts(256), &[]);
        let mut it = t.iter();
        it.seek_to_first();
        assert!(!it.valid());
        it.seek_to_last();
        assert!(!it.valid());
        it.seek(b"anything");
        assert!(!it.valid());
        assert!(it.status().is_ok());
    }

    #[test]
    fn a_single_entry_table() {
        let es = dense(1);
        let t = table(&opts(256), &es);
        let mut it = t.iter();
        it.seek_to_first();
        assert_at(&it, &es, Some(0), "first");
        it.next();
        assert!(!it.valid());
        it.seek_to_last();
        assert_at(&it, &es, Some(0), "last");
        it.prev();
        assert!(!it.valid());
        it.seek(&es[0].0);
        assert_at(&it, &es, Some(0), "seek exact");
        it.seek(b"zzz");
        assert!(!it.valid());
        assert!(it.status().is_ok());
    }

    // ------------------------------------------------------------------ scans

    #[test]
    fn forward_scan_visits_every_entry_in_order() {
        for (name, o, es) in shapes() {
            let t = table(&o, &es);
            assert_entries(collect_forward(&mut t.iter()), &es, &format!("{name}"));
        }
    }

    #[test]
    fn backward_scan_visits_every_entry_in_reverse() {
        for (name, o, es) in shapes() {
            let t = table(&o, &es);
            assert_entries(collect_backward(&mut t.iter()), &es, &format!("{name}"));
        }
    }

    #[test]
    fn the_shapes_really_span_several_blocks() {
        // guards the other tests: a table that fits one block proves nothing
        for (name, o, es) in shapes() {
            let blocks = block_handles(&table(&o, &es)).len();
            assert!(blocks >= 2, "{name}: only {blocks} blocks");
        }
        // sparse/256 is one entry per block
        let t = table(&opts(256), &sparse(60));
        assert_eq!(block_handles(&t).len(), 60);
    }

    #[test]
    fn the_scan_can_be_repeated_on_the_same_iterator() {
        let es = dense(300);
        let t = table(&opts(256), &es);
        let mut it = t.iter();
        assert_entries(collect_forward(&mut it), &es, "");
        assert_entries(collect_forward(&mut it), &es, "");
        assert_entries(collect_backward(&mut it), &es, "");
        assert_entries(collect_forward(&mut it), &es, "");
    }

    #[test]
    fn iterating_past_the_end_stays_invalid_until_repositioned() {
        let es = dense(300);
        let t = table(&opts(256), &es);
        let mut it = t.iter();
        it.seek_to_last();
        it.next();
        assert!(!it.valid());
        assert!(it.status().is_ok());
        it.seek_to_first();
        assert_at(&it, &es, Some(0), "after reposition");
        it.prev();
        assert!(!it.valid());
        assert!(it.status().is_ok());
        it.seek_to_last();
        assert_at(&it, &es, Some(es.len() - 1), "last again");
    }

    // ------------------------------------------------------------------ seeks

    #[test]
    fn seek_finds_each_key_and_the_gaps_between_keys() {
        for (name, o, es) in shapes() {
            let t = table(&o, &es);
            let cmp = BytewiseComparator;
            let mut it = t.iter();
            for (i, (k, _)) in es.iter().enumerate() {
                it.seek(k);
                assert_at(&it, &es, Some(i), &format!("{name}: seek {i}"));
                // just after the key: lands on the next entry
                let mut after = k.clone();
                after.push(0);
                it.seek(&after);
                assert_at(
                    &it,
                    &es,
                    model_seek(&es, &cmp, &after),
                    &format!("{name}: seek after {i}"),
                );
                // just before the key
                let mut before = k.clone();
                *before.last_mut().unwrap() -= 1;
                it.seek(&before);
                assert_at(
                    &it,
                    &es,
                    model_seek(&es, &cmp, &before),
                    &format!("{name}: seek before {i}"),
                );
            }
        }
    }

    #[test]
    fn seek_below_the_first_and_above_the_last_key() {
        for (name, o, es) in shapes() {
            let t = table(&o, &es);
            let mut it = t.iter();
            it.seek(b"");
            assert_at(&it, &es, Some(0), &format!("{name}: empty target"));
            it.seek(b"a");
            assert_at(&it, &es, Some(0), &format!("{name}: below"));
            it.seek(b"zzz");
            assert!(!it.valid(), "{name}: above");
            assert!(it.status().is_ok(), "{name}");
        }
    }

    /// The case that needs `skip_empty_forward` in `seek`: the target lies
    /// between a block's last key and that block's (shortened) separator, so
    /// the index picks a block that has nothing at or after the target.
    #[test]
    fn seek_between_a_blocks_last_key_and_its_separator_moves_to_the_next_block() {
        let es = sparse(60);
        let t = table(&opts(256), &es);

        // the setup only exercises the case if a separator is above its key
        let mut idx = t.index_iter();
        idx.seek_to_first();
        assert!(
            idx.key() > es[0].0.as_slice(),
            "separator {:?} was not shortened above {:?}",
            String::from_utf8_lossy(idx.key()),
            String::from_utf8_lossy(&es[0].0)
        );

        let cmp = BytewiseComparator;
        let mut it = t.iter();
        for i in 0..es.len() {
            for delta in [1usize, 2, 500, 1000, 1999] {
                let target = format!("key-{:06}", i * 2000 + delta).into_bytes();
                it.seek(&target);
                assert_at(
                    &it,
                    &es,
                    model_seek(&es, &cmp, &target),
                    &format!("seek {}", String::from_utf8_lossy(&target)),
                );
            }
        }
    }

    #[test]
    fn seek_then_next_and_prev_cross_block_boundaries() {
        for (name, o, es) in shapes() {
            let t = table(&o, &es);
            let mut it = t.iter();
            for start in (0..es.len()).step_by(7) {
                it.seek(&es[start].0);
                assert_at(&it, &es, Some(start), &format!("{name}: seek {start}"));
                // forward to the end
                let mut i = start;
                while it.valid() {
                    assert_at(&it, &es, Some(i), &format!("{name}: next from {start}"));
                    i += 1;
                    it.next();
                }
                assert_eq!(i, es.len(), "{name}: forward from {start} stopped early");

                // backward to the start
                it.seek(&es[start].0);
                let mut i = start as isize;
                while it.valid() {
                    assert_at(
                        &it,
                        &es,
                        Some(i as usize),
                        &format!("{name}: prev from {start}"),
                    );
                    i -= 1;
                    it.prev();
                }
                assert_eq!(i, -1, "{name}: backward from {start} stopped early");
            }
        }
    }

    #[test]
    fn next_then_prev_returns_to_the_same_entry_across_every_boundary() {
        for (name, o, es) in shapes() {
            let t = table(&o, &es);
            let mut it = t.iter();
            for i in 0..es.len() - 1 {
                it.seek(&es[i].0);
                it.next();
                assert_at(&it, &es, Some(i + 1), &format!("{name}: next {i}"));
                it.prev();
                assert_at(&it, &es, Some(i), &format!("{name}: prev {i}"));
            }
            for i in 1..es.len() {
                it.seek(&es[i].0);
                it.prev();
                assert_at(&it, &es, Some(i - 1), &format!("{name}: prev {i}"));
                it.next();
                assert_at(&it, &es, Some(i), &format!("{name}: next {i}"));
            }
        }
    }

    // ------------------------------------------------------------ random walk

    /// Deterministic xorshift, so a failure can be reproduced.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Random seeks, nexts and prevs, compared with a position in a Vec.
    fn random_walk(o: &TableOptions, es: &[Entry], gap: usize, seed: u64) {
        let t = table(o, es);
        let cmp = o.comparator.clone();
        let mut it = t.iter();
        let mut rng = Rng(seed);
        let mut pos: Option<usize> = None;
        for step in 0..4000 {
            match rng.below(6) {
                0 => {
                    it.seek_to_first();
                    pos = if es.is_empty() { None } else { Some(0) };
                }
                1 => {
                    it.seek_to_last();
                    pos = es.len().checked_sub(1);
                }
                2 => {
                    let i = rng.below(es.len() + 2);
                    let target =
                        format!("key-{:06}", i * gap + rng.below(gap.max(1) + 1)).into_bytes();
                    it.seek(&target);
                    pos = model_seek(es, cmp.as_ref(), &target);
                }
                3 | 4 => {
                    if let Some(p) = pos {
                        it.next();
                        pos = if p + 1 < es.len() { Some(p + 1) } else { None };
                    }
                }
                _ => {
                    if let Some(p) = pos {
                        it.prev();
                        pos = p.checked_sub(1);
                    }
                }
            }
            assert_at(&it, es, pos, &format!("step {step}"));
            assert!(it.status().is_ok());
        }
    }

    #[test]
    fn random_walk_matches_the_model() {
        random_walk(&opts(4096), &dense(500), 1, 1);
        random_walk(&opts(256), &dense(500), 1, 2);
        random_walk(&opts(32), &dense(200), 1, 3);
        random_walk(&opts(256), &entries(300, 10, 20), 10, 4);
        random_walk(&opts(256), &sparse(80), 2000, 5);
        random_walk(&opts(4096), &sparse(80), 2000, 6);
    }

    // ------------------------------------------------------------ comparators

    #[test]
    fn a_reverse_comparator_scans_and_seeks_in_its_own_order() {
        let mut o = opts(256);
        o.comparator = Arc::new(Reverse);
        let mut es = sparse(60);
        es.reverse();
        let t = table(&o, &es);
        assert_entries(collect_forward(&mut t.iter()), &es, "");
        assert_entries(collect_backward(&mut t.iter()), &es, "");

        let mut it = t.iter();
        for i in 0..60usize {
            for delta in [0usize, 1, 1000, 1999] {
                let target = format!("key-{:06}", i * 2000 + delta).into_bytes();
                it.seek(&target);
                assert_at(
                    &it,
                    &es,
                    model_seek(&es, &Reverse, &target),
                    &format!("seek {}", String::from_utf8_lossy(&target)),
                );
            }
        }
    }

    #[test]
    fn a_case_insensitive_comparator_seeks_across_cases() {
        let mut o = opts(128);
        o.comparator = Arc::new(NoCase);
        let es: Vec<Entry> = (0..200)
            .map(|i| (format!("key-{i:04}").into_bytes(), value(i, 40)))
            .collect();
        let t = table(&o, &es);
        assert_entries(collect_forward(&mut t.iter()), &es, "");
        let mut it = t.iter();
        for i in 0..200 {
            let upper = format!("KEY-{i:04}").into_bytes();
            it.seek(&upper);
            assert_at(&it, &es, Some(i), &format!("seek {i}"));
        }
    }

    // ------------------------------------------------------------------ reads

    #[test]
    fn a_full_scan_reads_each_data_block_exactly_once() {
        for o in [opts(256), opts(32)] {
            let es = dense(300);
            let (t, reads, _) = open_test_file(o.clone(), build(&o, &es));
            let blocks = block_handles(&t).len();
            reads.store(0, AtomicOrdering::SeqCst);
            assert_entries(collect_forward(&mut t.iter()), &es, "");
            assert_eq!(reads.load(AtomicOrdering::SeqCst), blocks, "forward");

            reads.store(0, AtomicOrdering::SeqCst);
            assert_entries(collect_backward(&mut t.iter()), &es, "");
            assert_eq!(reads.load(AtomicOrdering::SeqCst), blocks, "backward");
        }
    }

    #[test]
    fn staying_inside_one_block_does_not_read_again() {
        let es = dense(300);
        let (t, reads, _) = open_test_file(opts(4096), build(&opts(4096), &es));
        let mut it = t.iter();
        it.seek(&es[3].0);
        let after_first = reads.load(AtomicOrdering::SeqCst);
        it.seek(&es[4].0);
        it.next();
        it.prev();
        it.seek_to_first();
        assert_eq!(reads.load(AtomicOrdering::SeqCst), after_first);
    }

    #[test]
    fn creating_an_iterator_reads_nothing() {
        let es = dense(300);
        let (t, reads, _) = open_test_file(opts(256), build(&opts(256), &es));
        reads.store(0, AtomicOrdering::SeqCst);
        let _it = t.iter();
        assert_eq!(reads.load(AtomicOrdering::SeqCst), 0);
    }

    // ------------------------------------------------------------ independence

    #[test]
    fn iterators_over_one_table_do_not_disturb_each_other() {
        let es = dense(300);
        let t = table(&opts(256), &es);
        let mut a = t.iter();
        let mut b = t.iter();
        a.seek(&es[10].0);
        b.seek(&es[200].0);
        a.next();
        b.prev();
        assert_at(&a, &es, Some(11), "a");
        assert_at(&b, &es, Some(199), "b");
    }

    #[test]
    fn an_iterator_keeps_the_table_alive() {
        let es = dense(300);
        let t = table(&opts(256), &es);
        let mut it = t.iter();
        drop(t);
        assert_entries(collect_forward(&mut it), &es, "");
    }

    // ----------------------------------------------------------------- errors

    #[test]
    fn a_failing_read_stops_the_scan_with_an_error() {
        let o = opts(256);
        let es = dense(300);
        let (t, _, fail) = open_test_file(o.clone(), build(&o, &es));
        let mut it = t.iter();
        it.seek_to_first();
        assert!(it.valid());
        fail.store(true, AtomicOrdering::SeqCst);
        let mut seen = 0;
        while it.valid() {
            seen += 1;
            it.next();
        }
        assert!(seen < es.len(), "the scan ran past the failure");
        assert!(it.status().is_err());
    }

    #[test]
    fn a_failing_first_read_is_reported_by_status() {
        let o = opts(256);
        let (t, _, fail) = open_test_file(o.clone(), build(&o, &dense(300)));
        fail.store(true, AtomicOrdering::SeqCst);
        for how in 0..3 {
            let mut it = t.iter();
            match how {
                0 => it.seek_to_first(),
                1 => it.seek_to_last(),
                _ => it.seek(b"key-000100"),
            }
            assert!(!it.valid(), "{how}");
            assert!(it.status().is_err(), "{how}");
        }
    }

    #[test]
    fn an_error_is_sticky_even_after_the_cause_goes_away() {
        let o = opts(256);
        let es = dense(300);
        let (t, _, fail) = open_test_file(o.clone(), build(&o, &es));
        let mut it = t.iter();
        fail.store(true, AtomicOrdering::SeqCst);
        it.seek_to_first();
        assert!(it.status().is_err());
        fail.store(false, AtomicOrdering::SeqCst);
        it.seek_to_first();
        assert!(!it.valid());
        assert!(it.status().is_err());
        // a fresh iterator is fine
        assert_entries(collect_forward(&mut t.iter()), &es, "");
    }

    #[test]
    fn a_corrupt_block_in_the_middle_ends_the_scan_there() {
        let o = opts(256);
        let es = dense(300);
        let mut bytes = build(&o, &es);
        let probe = open_bytes(o.clone(), bytes.clone());
        let handles = block_handles(&probe);
        let bad = handles.len() / 2;
        bytes[handles[bad].offset as usize + 3] ^= 0xFF; // checksum catches it
        let t = open_bytes(o, bytes);

        let mut it = t.iter();
        let got = collect_forward(&mut it);
        assert!(!got.is_empty() && got.len() < es.len());
        assert_eq!(
            got.as_slice(),
            &es[..got.len()],
            "entries before the damage"
        );
        assert!(it.status().is_err());
        assert!(!it.valid());

        // from the end it stops at the damaged block too
        let mut it = t.iter();
        let got = collect_backward(&mut it);
        assert!(!got.is_empty() && got.len() < es.len());
        assert_eq!(got.as_slice(), &es[es.len() - got.len()..]);
        assert!(it.status().is_err());
    }

    #[test]
    fn seeking_into_a_corrupt_block_is_an_error_not_a_miss() {
        let o = opts(256);
        let es = dense(300);
        let mut bytes = build(&o, &es);
        let handles = block_handles(&open_bytes(o.clone(), bytes.clone()));
        bytes[handles[2].offset as usize + 3] ^= 0xFF;
        let t = open_bytes(o, bytes);
        let mut it = t.iter();
        it.seek(&es[0].0);
        assert!(it.valid()); // block 0 is fine
        // find a key that lives in block 2: scan block 0 and 1 to learn where
        let mut probe = t.iter();
        probe.seek_to_first();
        let mut i = 0;
        while probe.valid() && i < es.len() {
            i += 1;
            probe.next();
        }
        assert!(probe.status().is_err());
        it.seek(&es[i].0); // first entry at or after the damaged block
        assert!(!it.valid());
        assert!(it.status().is_err());
    }

    #[test]
    fn a_malformed_entry_is_an_error_not_a_panic() {
        let o = no_checksums(opts(256));
        let es = dense(300);
        let mut bytes = build(&o, &es);
        let handles = block_handles(&open_bytes(o.clone(), bytes.clone()));
        let at = handles[1].offset as usize;
        bytes[at + 1] = 0xFF;
        bytes[at + 2] = 0x7F;
        let t = open_bytes(o, bytes);
        let mut it = t.iter();
        let got = collect_forward(&mut it);
        assert!(got.len() < es.len());
        assert!(it.status().is_err());
    }

    fn no_checksums(mut o: TableOptions) -> TableOptions {
        o.verify_checksums = false;
        o
    }

    #[test]
    fn a_malformed_index_entry_is_reported_by_status() {
        use crate::table::format::Footer;
        let o = no_checksums(opts(256));
        let mut bytes = build(&o, &dense(300));
        let file = MemRandomAccessFile::new(bytes.clone());
        let footer = Footer::read_from(&file, bytes.len() as u64).unwrap();
        let at = footer.index_handle.offset as usize;
        bytes[at + 1] = 0xFF;
        bytes[at + 2] = 0x7F;
        let t = open_bytes(o, bytes);
        let mut it = t.iter();
        it.seek_to_first();
        assert!(!it.valid());
        assert!(it.status().is_err());
    }

    #[test]
    fn after_an_error_the_iterator_reads_nothing_more() {
        let o = opts(256);
        let (t, reads, fail) = open_test_file(o.clone(), build(&o, &dense(300)));
        let mut it = t.iter();
        fail.store(true, AtomicOrdering::SeqCst);
        it.seek_to_first();
        assert!(it.status().is_err());
        fail.store(false, AtomicOrdering::SeqCst);
        reads.store(0, AtomicOrdering::SeqCst);
        it.seek_to_first();
        it.seek(b"key-000100");
        it.seek_to_last();
        assert_eq!(reads.load(AtomicOrdering::SeqCst), 0);
        assert!(!it.valid());
    }

    #[test]
    fn arbitrary_byte_changes_never_panic() {
        let o = no_checksums(opts(128));
        let es = dense(120);
        let good = build(&o, &es);
        let data_end = {
            let t = open_bytes(o.clone(), good.clone());
            let h = *block_handles(&t).last().unwrap();
            (h.offset + h.size) as usize
        };
        for pos in (0..data_end).step_by(3) {
            for flip in [0x01u8, 0x80, 0xFF] {
                let mut bytes = good.clone();
                bytes[pos] ^= flip;
                let t = open_bytes(o.clone(), bytes);
                let mut it = t.iter();
                let mut n = 0;
                it.seek_to_first();
                while it.valid() && n < 10_000 {
                    let _ = (it.key(), it.value());
                    n += 1;
                    it.next();
                }
                it.seek_to_last();
                n = 0;
                while it.valid() && n < 10_000 {
                    n += 1;
                    it.prev();
                }
                it.seek(b"key-000050");
                let _ = it.status();
            }
        }
    }
}
