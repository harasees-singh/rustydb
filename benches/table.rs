//! Table benchmark: builds a table on disk, then times point lookups, seeks and
//! a full scan with and without the Bloom filter and the block cache.
//!
//! ```text
//! cargo bench --bench table
//! cargo bench --bench table -- --entries 2000000 --reads 500000 --cache-mb 64
//! ```
//!
//! Options (all optional):
//!   --entries N      number of entries in the table            (1_000_000)
//!   --reads N        operations per read workload              (200_000)
//!   --value-size N   bytes per value                           (100)
//!   --block-size N   data block size in bytes                  (4096)
//!   --cache-mb N     block cache size for the cached config    (32)
//!   --verify 0|1     verify block checksums on read           (1)
//!   --dir PATH       where the table files go                  (system temp dir)
//!   --keep           do not delete the table files afterwards
//!
//! The table is written just before it is read, so the operating system's page
//! cache holds it and "disk" reads here are really memcpy from the page cache.
//! The numbers show the CPU cost of the table code (index search, filter probe,
//! block parse and seek), and how much of it the block cache saves. They do not
//! show the cost of a real disk read.

use rustydb::cache::policy::policy_impl::lru::LRUEvictionPolicy;
use rustydb::cache::{Cache, ShardedCache};
use rustydb::env::file::posix::posix_random_access_file::PosixRandomAccessFile;
use rustydb::env::file::posix::posix_writable_file::PosixWritableFile;
use rustydb::iterator::traits::Cursor;
use rustydb::table::block::block::Block;
use rustydb::table::options::{BlockCacheKey, TableOptions};
use rustydb::table::table::Table;
use rustydb::table::table_builder::TableBuilder;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const KEY_LEN: usize = 16;

struct Args {
    entries: u64,
    reads: u64,
    value_size: usize,
    block_size: usize,
    cache_mb: usize,
    verify: bool,
    dir: PathBuf,
    keep: bool,
}

fn parse_args() -> Args {
    let mut a = Args {
        entries: 1_000_000,
        reads: 200_000,
        value_size: 100,
        block_size: 4096,
        cache_mb: 32,
        verify: true,
        dir: std::env::temp_dir(),
        keep: false,
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        let value = |i: usize| -> &str {
            argv.get(i + 1)
                .unwrap_or_else(|| panic!("{} needs a value", argv[i]))
        };
        match argv[i].as_str() {
            "--entries" => a.entries = value(i).parse().expect("--entries"),
            "--reads" => a.reads = value(i).parse().expect("--reads"),
            "--value-size" => a.value_size = value(i).parse().expect("--value-size"),
            "--block-size" => a.block_size = value(i).parse().expect("--block-size"),
            "--cache-mb" => a.cache_mb = value(i).parse().expect("--cache-mb"),
            "--verify" => a.verify = value(i) != "0",
            "--dir" => a.dir = PathBuf::from(value(i)),
            "--keep" => {
                a.keep = true;
                i += 1;
                continue;
            }
            _ => {
                // cargo passes flags such as `--bench`; ignore anything unknown
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    assert!(a.entries >= 1000, "--entries must be at least 1000");
    a
}

// ---------------------------------------------------------------------- data

/// Writes `i` as 16 decimal digits, so keys sort in numeric order.
fn fill_key(buf: &mut Vec<u8>, i: u64) {
    buf.clear();
    buf.resize(KEY_LEN, b'0');
    let mut x = i;
    for p in (0..KEY_LEN).rev() {
        buf[p] = b'0' + (x % 10) as u8;
        x /= 10;
    }
}

/// A key that is not in the table but sorts between key `i` and key `i + 1`, so
/// a lookup has to go through the index and the filter to find that out.
fn fill_miss_key(buf: &mut Vec<u8>, i: u64) {
    fill_key(buf, i);
    buf.push(b'.');
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

// --------------------------------------------------------------------- tables

fn table_opts(args: &Args, filter: bool) -> TableOptions {
    let mut o = TableOptions::default();
    o.block_size = args.block_size;
    o.verify_checksums = args.verify;
    if !filter {
        o.filter_policy = None;
    }
    o
}

/// Builds the table file. Returns its size and how long the build took.
fn build_table(path: &Path, args: &Args, filter: bool) -> (u64, Duration) {
    let opts = table_opts(args, filter);
    let file = PosixWritableFile::create(path).expect("create table file");
    let mut builder = TableBuilder::new(opts, Box::new(file)).expect("table builder");
    let value = vec![b'v'; args.value_size];
    let mut key = Vec::with_capacity(KEY_LEN + 1);
    let start = Instant::now();
    for i in 0..args.entries {
        fill_key(&mut key, i);
        builder.add(&key, &value).expect("add");
    }
    let size = builder.finish().expect("finish");
    (size, start.elapsed())
}

type BlockCache = ShardedCache<BlockCacheKey, Block, LRUEvictionPolicy>;

/// Opens a table file, with a fresh block cache of `cache_bytes` if non-zero.
fn open_table(
    path: &Path,
    args: &Args,
    filter: bool,
    cache_bytes: usize,
) -> (Arc<Table>, Option<Arc<BlockCache>>) {
    let mut opts = table_opts(args, filter);
    let cache = (cache_bytes > 0).then(|| Arc::new(BlockCache::new(cache_bytes)));
    if let Some(c) = &cache {
        opts.block_cache = Some(Arc::clone(c) as Arc<dyn Cache<BlockCacheKey, Block>>);
    }
    let file = PosixRandomAccessFile::open(path).expect("open table file");
    let size = file.size();
    let table = Table::open(opts, Arc::new(file), size).expect("open table");
    (Arc::new(table), cache)
}

// ------------------------------------------------------------------ workloads

/// Runs `f` `ops` times, once as an unmeasured warm-up, then timed.
fn time_ops(ops: u64, mut f: impl FnMut(u64)) -> Duration {
    for i in 0..ops {
        f(i);
    }
    let start = Instant::now();
    for i in 0..ops {
        f(i);
    }
    start.elapsed()
}

struct Row {
    config: String,
    workload: &'static str,
    ops: u64,
    elapsed: Duration,
    /// bytes processed, for workloads where MB/s is meaningful
    bytes: Option<u64>,
}

impl Row {
    fn print(&self) {
        let ns = self.elapsed.as_nanos() as f64 / self.ops as f64;
        let ops_s = 1e9 / ns;
        let mbs = match self.bytes {
            Some(b) => format!("{:>9.1}", b as f64 / 1e6 / self.elapsed.as_secs_f64()),
            None => format!("{:>9}", "-"),
        };
        println!(
            "{:<24} {:<12} {:>10.0} {:>13.0} {}",
            self.config, self.workload, ns, ops_s, mbs
        );
    }
}

fn run_reads(config: &str, table: &Arc<Table>, args: &Args) -> Vec<Row> {
    let n = args.entries;
    let ops = args.reads;
    let mut rows = Vec::new();
    let mut key = Vec::with_capacity(KEY_LEN + 1);

    // lookups of keys that exist, uniformly over the whole table
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let mut hits = 0u64;
    let elapsed = time_ops(ops, |_| {
        fill_key(&mut key, rng.next() % n);
        if let Some(v) = table.get(&key).expect("get") {
            hits += black_box(v.len() > 0) as u64;
        }
    });
    assert_eq!(hits, ops * 2, "every lookup of an existing key must hit");
    rows.push(Row { config: config.into(), workload: "get-hit", ops, elapsed, bytes: None });

    // lookups of keys that do not exist but fall inside the table's range
    let mut rng = Rng(0xD1B54A32D192ED03);
    let mut found = 0u64;
    let elapsed = time_ops(ops, |_| {
        fill_miss_key(&mut key, rng.next() % n);
        found += table.get(&key).expect("get").is_some() as u64;
    });
    assert_eq!(found, 0, "a missing key must not be found");
    rows.push(Row { config: config.into(), workload: "get-miss", ops, elapsed, bytes: None });

    // 90% of lookups go to 0.1% of the keys: the shape a block cache is for
    let hot = (n / 1000).max(1);
    let mut rng = Rng(0x2545F4914F6CDD1D);
    let elapsed = time_ops(ops, |_| {
        let r = rng.next();
        let i = if r % 10 < 9 { (rng.next() % hot) * (n / hot) } else { rng.next() % n };
        fill_key(&mut key, i);
        black_box(table.get(&key).expect("get"));
    });
    rows.push(Row { config: config.into(), workload: "get-hot", ops, elapsed, bytes: None });

    // seek to a random key through the two-level iterator
    let mut rng = Rng(0x94D049BB133111EB);
    let mut it = table.iter();
    let elapsed = time_ops(ops, |_| {
        fill_key(&mut key, rng.next() % n);
        it.seek(&key);
        assert!(it.valid());
        black_box(it.key().len());
    });
    rows.push(Row { config: config.into(), workload: "seek", ops, elapsed, bytes: None });

    rows
}

fn run_scan(config: &str, table: &Arc<Table>, args: &Args) -> Row {
    let mut it = table.iter();
    let start = Instant::now();
    it.seek_to_first();
    let mut count = 0u64;
    let mut bytes = 0u64;
    while it.valid() {
        bytes += (it.key().len() + it.value().len()) as u64;
        count += 1;
        it.next();
    }
    let elapsed = start.elapsed();
    assert_eq!(count, args.entries, "a scan must visit every entry");
    it.status().expect("scan status");
    Row { config: config.into(), workload: "scan", ops: count, elapsed, bytes: Some(bytes) }
}

// ----------------------------------------------------------------------- main

fn main() {
    let args = parse_args();
    let dir = args.dir.join(format!("rustydb-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create bench dir");
    let with_filter = dir.join("filter.table");
    let without_filter = dir.join("nofilter.table");

    println!(
        "entries={} value={}B block={}B reads/workload={} cache={}MB verify={} dir={}",
        args.entries, args.value_size, args.block_size, args.reads, args.cache_mb,
        args.verify as u8, dir.display()
    );
    println!();
    println!("build");
    for (name, path, filter) in [("filter", &with_filter, true), ("no filter", &without_filter, false)] {
        let (size, took) = build_table(path, &args, filter);
        println!(
            "  {:<10} {:>8.1} MB  {:>7.2} s  {:>7.1} MB/s  {:>6.0} ns/entry",
            name,
            size as f64 / 1e6,
            took.as_secs_f64(),
            size as f64 / 1e6 / took.as_secs_f64(),
            took.as_nanos() as f64 / args.entries as f64,
        );
    }

    println!();
    println!(
        "{:<24} {:<12} {:>10} {:>13} {:>9}",
        "config", "workload", "ns/op", "ops/s", "MB/s"
    );
    let cache_bytes = args.cache_mb << 20;
    let configs: [(String, &PathBuf, bool, usize); 3] = [
        ("no filter, no cache".into(), &without_filter, false, 0),
        ("filter, no cache".into(), &with_filter, true, 0),
        (format!("filter, {}MB cache", args.cache_mb), &with_filter, true, cache_bytes),
    ];
    for (name, path, filter, cache) in &configs {
        let (table, block_cache) = open_table(path, &args, *filter, *cache);
        for row in run_reads(name, &table, &args) {
            row.print();
        }
        run_scan(name, &table, &args).print();
        if let Some(c) = block_cache {
            println!("{:<24} (cache holds {:.1} MB)", "", c.total_charge() as f64 / 1e6);
        }
        println!();
    }

    if args.keep {
        println!("kept {}", dir.display());
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
