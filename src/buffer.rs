//! Lazy, incremental line access to a single input source (file or stdin).
//!
//! Reads are performed on demand so that opening a large file does not block
//! the first screen draw (`startup-large-file`, 5000-line fixture): only as
//! far as a caller actually asks is the input ever read.
//!
//! Two stores back a buffer:
//!
//! - A regular file is *indexed*, not copied: the buffer keeps one offset
//!   per line and reads a line's bytes back from the file when it is asked
//!   for, through a small bounded cache of file blocks. Memory therefore
//!   grows with the number of lines (8 bytes each), not with the size of
//!   the file, so a log larger than RAM can be paged to its end, searched
//!   and filtered. The open file handle keeps reading the same file even
//!   if it is renamed away (log rotation); follow mode re-opens the path.
//! - Anything that cannot be read twice (stdin, a FIFO, a character
//!   device) is kept in memory as it arrives.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};

pub enum Source {
    File(PathBuf),
    /// Read on a background thread and handed over in chunks (see
    /// `StreamReader`): crossterm reads keyboard events from the controlling
    /// tty on Unix, not from `std::io::stdin()`, so piping content over
    /// stdin does not conflict with key handling, and follow mode can ask
    /// "is a new line ready?" without blocking.
    Stdin,
}

/// Capacity of the read buffer wrapped around an in-memory source, and of
/// each read the stdin thread makes. Larger than `BufReader`'s 8 KiB
/// default to cut read syscalls when a whole input is consumed; `read` on
/// a pipe or tty still returns whatever is available, so it never waits to
/// fill it.
const READ_BUF_CAPACITY: usize = 64 * 1024;

/// Bytes an indexed file is scanned for newlines per read. Reads come from
/// the page cache for a file being paged, so the size mostly sets the
/// syscall count of a whole-file scan (`G`, `-M`, a search that runs to
/// the end): 256 KiB keeps that to ~4 per MiB.
const SCAN_CHUNK: usize = 256 * 1024;

/// The first scan read of an indexed file (see `Indexed::scan_next`).
const FIRST_SCAN: usize = 16 * 1024;

/// Indexed files: a cached block covers at least this many bytes (aligned
/// to a multiple of it), more when a single line is longer.
const CACHE_BLOCK: u64 = 256 * 1024;

/// Indexed files: blocks kept at once (least recently used goes first).
/// A screen, a search scan or a filter scan touches one or two blocks at a
/// time; the rest let paging back and forth over a few screens stay off
/// the file. Bounds the cache to 4 MiB plus any over-long lines.
const CACHE_BLOCKS: usize = 16;

/// Chunks the stdin thread may read ahead of the pager (back-pressure:
/// a huge pipe is not slurped into memory before anyone scrolls).
const STREAM_CHANNEL_CHUNKS: usize = 8;

/// A read from a pipe waits for more data only while the producer keeps
/// sending: once it has been idle this long, the read returns what has
/// arrived (a live `kubectl logs -f | rless` shows its first screen
/// instead of hanging; `cat big | rless` never idles, so `G` still reaches
/// its true end).
const STREAM_IDLE: std::time::Duration = std::time::Duration::from_millis(150);

/// How long a stream read may wait for its next chunk.
#[derive(Debug, Clone, Copy)]
enum Wait {
    /// Until the producer has been idle for `STREAM_IDLE`.
    WhileFlowing,
    /// Not at all.
    No,
}

/// In-memory store: each cached line starts at a multiple of this offset
/// in the byte store. Word-aligned line starts keep `str::from_utf8` (run
/// on every line by search and filters) on its aligned word-at-a-time
/// path. Costs 3.5 padding bytes per line on average, far below the
/// per-line allocation overhead this layout replaces.
const LINE_ALIGN: usize = 8;

/// The first lines `sniff_binary` looks at.
const SNIFF_LINES: usize = 64;

/// What a follow-mode poll found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Growth {
    /// Nothing new.
    None,
    /// New lines were appended.
    Appended,
    /// The file was truncated or replaced (log rotation) and has been
    /// re-read from the start: every line number may now mean another line.
    Reset,
}

enum ReadOutcome {
    /// One line (with its newline, if it had one) was appended.
    Line,
    /// The input has ended.
    Eof,
    /// No complete line is available yet (pipes, and files in follow mode).
    Pending,
}

/// Stdin, read on a background thread in chunks.
struct StreamReader {
    rx: Receiver<Result<Vec<u8>, String>>,
    chunk: Vec<u8>,
    pos: usize,
    /// `chunk[pos..scanned]` is known to hold no newline.
    scanned: usize,
    closed: bool,
}

impl StreamReader {
    fn spawn() -> Self {
        let (tx, rx) = mpsc::sync_channel(STREAM_CHANNEL_CHUNKS);
        std::thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                let mut buf = vec![0u8; READ_BUF_CAPACITY];
                let msg = match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        Ok(buf)
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => Err(describe_io_error(&e)),
                };
                let failed = msg.is_err();
                if tx.send(msg).is_err() || failed {
                    break;
                }
            }
        });
        StreamReader {
            rx,
            chunk: Vec::new(),
            pos: 0,
            scanned: 0,
            closed: false,
        }
    }

    /// Appends the next line to `out`, waiting for data as `wait` allows;
    /// returns `Pending` when no complete line has arrived in time (a
    /// partial line stays here until its newline does).
    fn read_line(&mut self, out: &mut Vec<u8>, wait: Wait) -> Result<ReadOutcome, String> {
        loop {
            let from = self.scanned.max(self.pos);
            if let Some(i) = memchr::memchr(b'\n', &self.chunk[from..]) {
                let end = from + i + 1;
                out.extend_from_slice(&self.chunk[self.pos..end]);
                self.pos = end;
                self.scanned = end;
                return Ok(ReadOutcome::Line);
            }
            self.scanned = self.chunk.len();
            if self.closed {
                if self.pos == self.chunk.len() {
                    return Ok(ReadOutcome::Eof);
                }
                out.extend_from_slice(&self.chunk[self.pos..]);
                self.pos = self.chunk.len();
                return Ok(ReadOutcome::Line);
            }
            let next = match wait {
                Wait::WhileFlowing => match self.rx.recv_timeout(STREAM_IDLE) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => return Ok(ReadOutcome::Pending),
                    Err(RecvTimeoutError::Disconnected) => None,
                },
                Wait::No => match self.rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(TryRecvError::Empty) => return Ok(ReadOutcome::Pending),
                    Err(TryRecvError::Disconnected) => None,
                },
            };
            match next {
                Some(Ok(c)) => {
                    self.chunk.drain(..self.pos);
                    self.scanned -= self.pos;
                    self.pos = 0;
                    self.chunk.extend_from_slice(&c);
                }
                Some(Err(e)) => return Err(e),
                None => self.closed = true,
            }
        }
    }
}

/// Where an in-memory store reads from.
enum MemReader {
    /// A path that is not a regular file (FIFO, `/dev/fd/N` of a process
    /// substitution, a character device): read once, sequentially.
    File {
        inner: BufReader<File>,
        /// (device, inode) of the opened file, to notice log rotation.
        identity: Option<(u64, u64)>,
    },
    Stream(StreamReader),
}

/// Lines held in memory: one contiguous byte store (newlines stripped,
/// each line starting at a `LINE_ALIGN` boundary) indexed by per-line end
/// offsets, rather than one heap allocation per line.
struct Memory {
    reader: MemReader,
    /// Content of every cached line, newlines excluded, with zero padding
    /// between lines up to the next `LINE_ALIGN` boundary.
    data: Vec<u8>,
    /// `line_ends[n - 1]` is the end offset in `data` of line N (1-indexed);
    /// line N starts at the previous line's end rounded up to `LINE_ALIGN`
    /// (line 1 starts at 0).
    line_ends: Vec<usize>,
    /// `byte_totals[n - 1]`: input bytes through the end of line N,
    /// including that line's newline.
    byte_totals: Vec<usize>,
    /// Bytes of a file's unfinished last line, held back in follow mode.
    partial: Vec<u8>,
}

/// A regular file, indexed by line offsets and read back on demand.
struct Indexed {
    file: File,
    /// (device, inode) of the opened file, to notice log rotation.
    identity: Option<(u64, u64)>,
    /// `ends[n - 1]` is the file offset just past line N: past its
    /// newline, or past its last byte for an unterminated last line.
    ends: Vec<u64>,
    /// The last indexed line has no newline (the file ends without one).
    unterminated: bool,
    /// File bytes scanned for newlines so far. Bytes past the last line
    /// end are an unfinished line held back in follow mode.
    scanned: u64,
    scan_buf: Vec<u8>,
    /// Bytes the next scan read asks for: starts small so the first screen
    /// reads little, and doubles up to `scan_chunk` as reading goes on.
    scan_next: usize,
    /// The run of whole lines a forward or backward scan is reading (see
    /// `Buffer::scan_forward`); kept apart from `cache` so a scan over the
    /// whole file does not evict the blocks the screen is drawn from.
    run_buf: ReadBuf,
    /// Bytes scanned per read (`SCAN_CHUNK`; smaller in tests).
    scan_chunk: usize,
    cache: BlockCache,
}

/// Bytes read from a file into a reused buffer. The buffer only grows
/// (zero-filled once), so refilling it costs the read alone.
#[derive(Default)]
struct ReadBuf {
    buf: Vec<u8>,
    len: usize,
}

impl ReadBuf {
    fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Reads `len` bytes at `offset`; fewer if the file ends first (it was
    /// truncated under us) or a read fails.
    fn fill(&mut self, file: &File, offset: u64, len: usize) {
        if self.buf.len() < len {
            self.buf.resize(len, 0);
        }
        let mut got = 0;
        while got < len {
            match read_at(file, &mut self.buf[got..len], offset + got as u64) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        self.len = got;
    }

    /// Frees an over-long line's worth of buffer once it is no longer used.
    fn shrink(&mut self, keep: usize) {
        if self.buf.len() > 4 * keep && self.len <= keep {
            self.buf.truncate(keep);
            self.buf.shrink_to_fit();
        }
    }
}

/// A run of file bytes read for `Indexed::line`.
struct Block {
    start: u64,
    data: ReadBuf,
    last_used: u64,
}

/// A few recently used file blocks (see `CACHE_BLOCK`, `CACHE_BLOCKS`).
struct BlockCache {
    blocks: Vec<Block>,
    /// `CACHE_BLOCK` (smaller in tests).
    block: u64,
    /// Index of the block the last lookup used: line-by-line scans hit it
    /// for every line of the block.
    hit: usize,
    clock: u64,
}

impl BlockCache {
    fn new(block: u64) -> Self {
        BlockCache {
            blocks: Vec::new(),
            block,
            hit: 0,
            clock: 0,
        }
    }

    fn holds(b: &Block, start: u64, end: u64) -> bool {
        b.start <= start && end <= b.start + b.data.len as u64
    }

    /// File bytes `start..end`, read through the cache. `limit` is the end
    /// of the indexed bytes (a block never reaches past it, so it holds
    /// only bytes the index has seen). A short read (the file was
    /// truncated under us) yields the bytes that could be read.
    fn get(&mut self, file: &File, start: u64, end: u64, limit: u64) -> &[u8] {
        let idx = match self.blocks.get(self.hit) {
            Some(b) if Self::holds(b, start, end) => self.hit,
            _ => match self.blocks.iter().position(|b| Self::holds(b, start, end)) {
                Some(i) => i,
                None => self.load(file, start, end, limit),
            },
        };
        self.hit = idx;
        self.clock += 1;
        let b = &mut self.blocks[idx];
        b.last_used = self.clock;
        let len = b.data.len as u64;
        let from = (start.saturating_sub(b.start)).min(len) as usize;
        let to = (end.saturating_sub(b.start)).min(len) as usize;
        &b.data.bytes()[from..to.max(from)]
    }

    fn load(&mut self, file: &File, start: u64, end: u64, limit: u64) -> usize {
        let block_start = start - start % self.block;
        let block_end = (block_start + self.block).min(limit).max(end);
        let idx = if self.blocks.len() < CACHE_BLOCKS {
            self.blocks.push(Block {
                start: 0,
                data: ReadBuf::default(),
                last_used: 0,
            });
            self.blocks.len() - 1
        } else {
            (0..self.blocks.len())
                .min_by_key(|&i| self.blocks[i].last_used)
                .expect("cache is full")
        };
        let b = &mut self.blocks[idx];
        b.start = block_start;
        b.data
            .fill(file, block_start, (block_end - block_start) as usize);
        b.data.shrink(self.block as usize);
        idx
    }
}

impl Indexed {
    fn open(file: File, identity: Option<(u64, u64)>, sizes: (usize, u64)) -> Self {
        Indexed {
            file,
            identity,
            ends: Vec::new(),
            unterminated: false,
            scanned: 0,
            scan_buf: Vec::new(),
            scan_next: FIRST_SCAN.min(sizes.0),
            run_buf: ReadBuf::default(),
            scan_chunk: sizes.0,
            cache: BlockCache::new(sizes.1),
        }
    }

    fn last_end(&self) -> u64 {
        self.ends.last().copied().unwrap_or(0)
    }

    /// Scans for newlines until `up_to` lines are indexed or the file
    /// ends; returns true at end of file. With `hold_partial` (follow
    /// mode) bytes after the last newline are not made a line.
    fn read_lines(&mut self, up_to: usize, hold_partial: bool) -> Result<bool, String> {
        while self.ends.len() < up_to {
            if self.scan_buf.len() < self.scan_next {
                self.scan_buf.resize(self.scan_next, 0);
            }
            let want = self.scan_next;
            self.scan_next = (self.scan_next * 2).min(self.scan_chunk);
            let n = match read_at(&self.file, &mut self.scan_buf[..want], self.scanned) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(describe_io_error(&e)),
            };
            if n == 0 {
                if self.scanned > self.last_end() && !hold_partial {
                    self.ends.push(self.scanned);
                    self.unterminated = true;
                }
                return Ok(true);
            }
            let base = self.scanned + 1;
            self.ends
                .extend(memchr::memchr_iter(b'\n', &self.scan_buf[..n]).map(|i| base + i as u64));
            self.scanned += n as u64;
        }
        Ok(false)
    }

    fn line(&mut self, n: usize) -> Option<&[u8]> {
        let end = *self.ends.get(n.checked_sub(1)?)?;
        let start = if n == 1 { 0 } else { self.ends[n - 2] };
        let content_end = if n == self.ends.len() && self.unterminated {
            end
        } else {
            end - 1
        };
        let limit = self.last_end();
        Some(self.cache.get(&self.file, start, content_end, limit))
    }

    /// File offset at which line `n` starts.
    fn line_start(&self, n: usize) -> u64 {
        if n <= 1 { 0 } else { self.ends[n - 2] }
    }

    /// File offset just past line `k`'s content (before its newline).
    fn content_end(&self, k: usize) -> u64 {
        let end = self.ends[k - 1];
        if k == self.ends.len() && self.unterminated {
            end
        } else {
            end - 1
        }
    }

    /// Bytes a scan reads per run (at least one whole line).
    fn run_budget(&self) -> u64 {
        self.cache.block
    }

    /// Last line of the run that starts at line `n`: as many whole lines
    /// as fit in the run budget, and at least line `n`.
    fn run_end_forward(&self, n: usize) -> usize {
        let limit = self.line_start(n) + self.run_budget();
        let fit = self.ends[n - 1..].partition_point(|&e| e <= limit);
        n + fit.max(1) - 1
    }

    /// First line of the run that ends at line `m` (see `run_end_forward`).
    fn run_start_backward(&self, m: usize) -> usize {
        let lo = self.ends[m - 1].saturating_sub(self.run_budget());
        if lo == 0 {
            return 1;
        }
        // Line p starts at ends[p - 2]: the first start at or after `lo`.
        (self.ends[..m - 1].partition_point(|&e| e < lo) + 2).min(m)
    }

    /// Reads lines `n..=m` into `run_buf`; returns the run's file offset.
    /// A short read (the file was truncated under us) leaves the run short.
    fn read_run(&mut self, n: usize, m: usize) -> u64 {
        let start = self.line_start(n);
        let len = (self.ends[m - 1] - start) as usize;
        self.run_buf.shrink(self.run_budget() as usize);
        self.run_buf.fill(&self.file, start, len);
        start
    }

    /// Line `k`'s content inside the run read from `run_start`.
    fn line_in_run(&self, k: usize, run_start: u64) -> &[u8] {
        let len = self.run_buf.len as u64;
        let from = (self.line_start(k) - run_start).min(len) as usize;
        let to = (self.content_end(k) - run_start).min(len) as usize;
        &self.run_buf.bytes()[from..to.max(from)]
    }

    /// Calls `each` for the lines of the run `n..=m` (read from
    /// `run_start`) that `candidates` finds a match in, in order, until it
    /// returns true: `Some(Some(k))` when it did at line k, `Some(None)`
    /// when it never did. `None` when the run cannot be searched as one
    /// text (it is not valid UTF-8): the caller visits every line.
    fn for_candidates(
        &self,
        n: usize,
        m: usize,
        run_start: u64,
        candidates: &regex::Regex,
        mut each: impl FnMut(usize, &[u8]) -> bool,
    ) -> Option<Option<usize>> {
        let text = std::str::from_utf8(self.run_buf.bytes()).ok()?;
        let mut pos = 0;
        while pos <= text.len() {
            let Some(found) = candidates.find_at(text, pos) else {
                break;
            };
            let at = run_start + found.start() as u64;
            let mut k = n + self.ends[n - 1..m].partition_point(|&e| e <= at);
            if k > m {
                // Past the run's last newline: an empty match there starts
                // the next line, outside the run; but an unterminated last
                // line ends at the end of the file, and so may its match.
                if at > self.content_end(m) {
                    break;
                }
                k = m;
            }
            if each(k, self.line_in_run(k, run_start)) {
                return Some(Some(k));
            }
            if k == m {
                break;
            }
            // The next candidate starts on a later line.
            pos = (self.ends[k - 1] - run_start) as usize;
        }
        Some(None)
    }

    /// Follow mode on: an unterminated last line may still grow, so it is
    /// taken back until its newline arrives.
    fn hold_partial(&mut self) {
        if self.unterminated {
            self.ends.pop();
            self.unterminated = false;
        }
    }

    /// Follow mode off: bytes held back become the last line again.
    fn release_partial(&mut self) {
        if self.scanned > self.last_end() {
            self.ends.push(self.scanned);
            self.unterminated = true;
        }
    }
}

impl Memory {
    fn new(reader: MemReader) -> Self {
        Memory {
            reader,
            data: Vec::new(),
            line_ends: Vec::new(),
            byte_totals: Vec::new(),
            partial: Vec::new(),
        }
    }

    /// Reads lines until `up_to` are cached; returns true at end of input.
    fn read_lines(&mut self, up_to: usize, wait: Wait, hold_partial: bool) -> Result<bool, String> {
        while self.line_ends.len() < up_to {
            let prev_end = self.data.len();
            let start = line_start(prev_end);
            self.data.resize(start, 0);
            self.data.append(&mut self.partial);
            let outcome = match &mut self.reader {
                MemReader::File { inner, .. } => match inner.read_until(b'\n', &mut self.data) {
                    Ok(_) if self.data.len() > start => Ok(ReadOutcome::Line),
                    Ok(_) => Ok(ReadOutcome::Eof),
                    Err(e) => Err(describe_io_error(&e)),
                },
                MemReader::Stream(stream) => stream.read_line(&mut self.data, wait),
            };
            let outcome = match outcome {
                Ok(o) => o,
                Err(e) => {
                    // read_until keeps whatever it read before failing;
                    // drop that partial line, as the per-line buffer used to.
                    self.data.truncate(prev_end);
                    return Err(e);
                }
            };
            match outcome {
                ReadOutcome::Eof => {
                    self.data.truncate(prev_end);
                    return Ok(true);
                }
                ReadOutcome::Pending => {
                    self.data.truncate(prev_end);
                    break;
                }
                ReadOutcome::Line => {}
            }
            let had_newline = self.data.last() == Some(&b'\n');
            if !had_newline && hold_partial && matches!(self.reader, MemReader::File { .. }) {
                // Still being written: keep it back until its newline comes.
                self.partial = self.data.split_off(start);
                self.data.truncate(prev_end);
                break;
            }
            if had_newline {
                self.data.pop();
            }
            let len = self.data.len() - start;
            let prev_total = self.byte_totals.last().copied().unwrap_or(0);
            self.byte_totals
                .push(prev_total + len + usize::from(had_newline));
            self.line_ends.push(self.data.len());
        }
        Ok(false)
    }

    fn line(&self, n: usize) -> Option<&[u8]> {
        let end = *self.line_ends.get(n.checked_sub(1)?)?;
        let start = if n == 1 {
            0
        } else {
            line_start(self.line_ends[n - 2])
        };
        Some(&self.data[start..end])
    }

    fn hold_partial(&mut self) {
        let n = self.line_ends.len();
        if n == 0 || !matches!(self.reader, MemReader::File { .. }) {
            return;
        }
        let len = self.line(n).map_or(0, <[u8]>::len);
        let before = if n >= 2 { self.byte_totals[n - 2] } else { 0 };
        if self.byte_totals[n - 1] - before == len {
            // No newline: the file's last line may still be growing.
            let start = if n == 1 {
                0
            } else {
                line_start(self.line_ends[n - 2])
            };
            self.partial = self.data.split_off(start);
            self.data
                .truncate(if n == 1 { 0 } else { self.line_ends[n - 2] });
            self.line_ends.pop();
            self.byte_totals.pop();
        }
    }

    fn release_partial(&mut self) {
        if self.partial.is_empty() {
            return;
        }
        // Show the unfinished line again, as a line without newline.
        let start = line_start(self.data.len());
        self.data.resize(start, 0);
        self.data.append(&mut self.partial);
        let len = self.data.len() - start;
        let prev_total = self.byte_totals.last().copied().unwrap_or(0);
        self.byte_totals.push(prev_total + len);
        self.line_ends.push(self.data.len());
    }
}

enum Store {
    Indexed(Indexed),
    Memory(Memory),
}

/// One input file (or stdin), with lines read incrementally.
pub struct Buffer {
    source: Source,
    store: Option<Store>,
    open_error: Option<String>,
    eof: bool,
    /// Follow mode: never block, and hold back a line until its newline
    /// arrives (it is still being written).
    follow: bool,
    /// Indexed files: scan read size and cache block size.
    sizes: (usize, u64),
}

impl Buffer {
    pub fn new(source: Source) -> Self {
        Buffer {
            source,
            store: None,
            open_error: None,
            eof: false,
            follow: false,
            sizes: (SCAN_CHUNK, CACHE_BLOCK),
        }
    }

    /// A buffer whose indexed file is scanned `scan` bytes at a time and
    /// cached in `block`-byte blocks, so tests can cross chunk and block
    /// boundaries (and observe laziness) with small files.
    #[cfg(test)]
    pub fn with_sizes(source: Source, scan: usize, block: u64) -> Self {
        Buffer {
            sizes: (scan, block),
            ..Buffer::new(source)
        }
    }

    pub fn display_name(&self) -> Option<String> {
        match &self.source {
            Source::File(p) => Some(p.display().to_string()),
            Source::Stdin => None,
        }
    }

    pub fn is_stream(&self) -> bool {
        matches!(self.source, Source::Stdin)
    }

    /// The file this buffer reads, if it reads one.
    pub fn path(&self) -> Option<&PathBuf> {
        match &self.source {
            Source::File(p) => Some(p),
            Source::Stdin => None,
        }
    }

    /// Discards everything read so far, so the file is read afresh (`R`,
    /// and after `v` edited it). Only a file can be read again: returns
    /// false for stdin.
    pub fn reload(&mut self) -> bool {
        if !matches!(self.source, Source::File(_)) {
            return false;
        }
        let (follow, sizes) = (self.follow, self.sizes);
        *self = Buffer::new(std::mem::replace(&mut self.source, Source::Stdin));
        self.follow = follow;
        self.sizes = sizes;
        true
    }

    fn ensure_open(&mut self) -> Result<(), String> {
        if self.store.is_some() {
            return Ok(());
        }
        if let Some(e) = &self.open_error {
            return Err(e.clone());
        }
        let store = match &self.source {
            Source::File(path) => match File::open(path) {
                Ok(f) => {
                    let meta = f.metadata().ok();
                    let identity = meta.as_ref().and_then(metadata_identity);
                    if meta.is_some_and(|m| m.is_file()) {
                        Store::Indexed(Indexed::open(f, identity, self.sizes))
                    } else {
                        Store::Memory(Memory::new(MemReader::File {
                            identity,
                            inner: BufReader::with_capacity(READ_BUF_CAPACITY, f),
                        }))
                    }
                }
                Err(e) => {
                    let msg = format!("{}: {}", path.display(), describe_io_error(&e));
                    self.open_error = Some(msg.clone());
                    return Err(msg);
                }
            },
            Source::Stdin => Store::Memory(Memory::new(MemReader::Stream(StreamReader::spawn()))),
        };
        self.store = Some(store);
        Ok(())
    }

    /// Reads lines until at least `up_to` lines are cached, or EOF. A pipe
    /// may stop short of both when its producer is idle (see
    /// `STREAM_IDLE`); in follow mode nothing waits at all.
    #[inline]
    pub fn ensure_lines_read(&mut self, up_to: usize) -> Result<(), String> {
        // Fast path for line-by-line scans over cached lines (search,
        // filters, rendering): a cached line implies the source opened (a
        // follow-mode reset clears the lines along with the store), so
        // this returns exactly what `read_lines` would. `up_to == 0` takes
        // the full path, which still reports an open error.
        if up_to > 0 && self.lines_cached() >= up_to {
            return Ok(());
        }
        let wait = if self.follow {
            Wait::No
        } else {
            Wait::WhileFlowing
        };
        self.read_lines(up_to, wait)
    }

    /// Reads, without waiting, the lines up to `up_to` that have already
    /// arrived. True when any line was added.
    pub fn read_ready(&mut self, up_to: usize) -> Result<bool, String> {
        let before = self.lines_cached();
        self.read_lines(up_to, Wait::No)?;
        Ok(self.lines_cached() > before)
    }

    /// True for a pipe that may still deliver more lines.
    pub fn is_open_stream(&self) -> bool {
        self.is_stream() && !self.eof && self.open_error.is_none()
    }

    fn read_lines(&mut self, up_to: usize, wait: Wait) -> Result<(), String> {
        self.ensure_open()?;
        if self.eof || self.lines_cached() >= up_to {
            return Ok(());
        }
        let hold_partial = self.follow;
        let at_eof = match self.store.as_mut().expect("opened above") {
            Store::Indexed(f) => f.read_lines(up_to, hold_partial)?,
            Store::Memory(m) => m.read_lines(up_to, wait, hold_partial)?,
        };
        if at_eof {
            self.eof = true;
        }
        Ok(())
    }

    /// Reads the entire remaining input. Used only when a true-EOF-dependent
    /// answer is required (absolute goto beyond a known line, `G` with no
    /// count, or window-clamping near the tail) — see §3 item 3 of the spec.
    /// On a pipe whose producer is idle, and in follow mode, "entire"
    /// means what has arrived.
    pub fn ensure_full_read(&mut self) -> Result<(), String> {
        self.ensure_open()?;
        while !self.eof {
            let before = self.lines_cached();
            self.ensure_lines_read(before + 4096)?;
            if self.lines_cached() == before && !self.eof {
                break;
            }
        }
        Ok(())
    }

    /// Switches follow mode on or off. On: reads never block, and an
    /// unfinished last line is taken back so its continuation joins it.
    pub fn set_follow(&mut self, on: bool) {
        if on == self.follow {
            return;
        }
        self.follow = on;
        if on {
            match &mut self.store {
                Some(Store::Indexed(f)) => f.hold_partial(),
                Some(Store::Memory(m)) => m.hold_partial(),
                None => {}
            }
            self.eof = false;
        } else {
            match &mut self.store {
                Some(Store::Indexed(f)) => f.release_partial(),
                Some(Store::Memory(m)) => m.release_partial(),
                None => {}
            }
        }
    }

    /// Follow mode: picks up whatever was appended since the last read. A
    /// file that shrank or was replaced at its path (log rotation) is
    /// re-opened and re-read from the start.
    pub fn poll_growth(&mut self) -> Result<Growth, String> {
        self.ensure_open()?;
        let mut reset = false;
        let opened = match &self.store {
            Some(Store::Indexed(f)) => Some((f.identity, f.scanned)),
            Some(Store::Memory(m)) => match &m.reader {
                MemReader::File { identity, .. } => Some((
                    *identity,
                    (m.byte_totals.last().copied().unwrap_or(0) + m.partial.len()) as u64,
                )),
                MemReader::Stream(_) => None,
            },
            None => None,
        };
        if let (Source::File(path), Some((identity, consumed))) = (&self.source, opened)
            && let Ok(meta) = std::fs::metadata(path)
        {
            let replaced = identity.is_some() && metadata_identity(&meta) != identity;
            reset = replaced || meta.len() < consumed;
        }
        if reset {
            self.store = None;
            self.ensure_open()?;
        }
        let before = self.lines_cached();
        self.eof = false;
        self.ensure_lines_read(usize::MAX)?;
        Ok(if reset {
            Growth::Reset
        } else if self.lines_cached() > before {
            Growth::Appended
        } else {
            Growth::None
        })
    }

    /// Visits lines from `from` on, in order, reading as it goes, until
    /// `visit(n, line)` returns true (then returns `Some(n)`) or the input
    /// ends (`None`; a pipe ends where its producer went idle).
    ///
    /// `candidates` lets a scan skip lines the caller's predicate cannot
    /// accept: when given, only lines in which that regex finds a match
    /// need be visited (see `search::candidate_regex`, whose regex finds a
    /// match on every line the line-by-line pattern matches, and on lines
    /// around them only when a match spans lines). An indexed file is read
    /// in runs of whole lines and searched a run at a time, which costs one
    /// regex call per run instead of one per line; any other input, and a
    /// run that is not valid UTF-8, visits every line.
    pub fn scan_forward(
        &mut self,
        from: usize,
        candidates: Option<&regex::Regex>,
        mut visit: impl FnMut(usize, &[u8]) -> bool,
    ) -> Result<Option<usize>, String> {
        let mut n = from.max(1);
        loop {
            self.ensure_lines_read(n)?;
            match self.store.as_mut() {
                Some(Store::Indexed(f)) => {
                    if n > f.ends.len() {
                        return Ok(None);
                    }
                    let m = f.run_end_forward(n);
                    let run_start = f.read_run(n, m);
                    let f = &*f;
                    let searched =
                        candidates.and_then(|re| f.for_candidates(n, m, run_start, re, &mut visit));
                    match searched {
                        Some(Some(k)) => return Ok(Some(k)),
                        Some(None) => {}
                        None => {
                            for k in n..=m {
                                if visit(k, f.line_in_run(k, run_start)) {
                                    return Ok(Some(k));
                                }
                            }
                        }
                    }
                    n = m + 1;
                }
                _ => {
                    let Some(raw) = self.line(n) else {
                        return Ok(None);
                    };
                    if visit(n, raw) {
                        return Ok(Some(n));
                    }
                    n += 1;
                }
            }
        }
    }

    /// Like `scan_forward`, but visits lines `from` down to 1, and only
    /// lines already read (a caller reads through `from` first).
    pub fn scan_backward(
        &mut self,
        from: usize,
        candidates: Option<&regex::Regex>,
        mut visit: impl FnMut(usize, &[u8]) -> bool,
    ) -> Option<usize> {
        let mut m = from.min(self.lines_cached());
        if let Some(Store::Indexed(f)) = self.store.as_mut() {
            let mut lines = Vec::new();
            while m >= 1 {
                let p = f.run_start_backward(m);
                let run_start = f.read_run(p, m);
                let f = &*f;
                lines.clear();
                let searched = candidates.and_then(|re| {
                    f.for_candidates(p, m, run_start, re, |k, _| {
                        lines.push(k);
                        false
                    })
                });
                if searched.is_none() {
                    lines.extend(p..=m);
                }
                for &k in lines.iter().rev() {
                    if visit(k, f.line_in_run(k, run_start)) {
                        return Some(k);
                    }
                }
                m = p - 1;
            }
            return None;
        }
        while m >= 1 {
            if let Some(raw) = self.line(m)
                && visit(m, raw)
            {
                return Some(m);
            }
            m -= 1;
        }
        None
    }

    /// Line `n` (1-indexed), newline excluded, if it has been read. Takes
    /// `&mut self` because an indexed file's lines are read back through
    /// its block cache.
    #[inline]
    pub fn line(&mut self, n: usize) -> Option<&[u8]> {
        match self.store.as_mut()? {
            Store::Indexed(f) => f.line(n),
            Store::Memory(m) => m.line(n),
        }
    }

    #[inline]
    pub fn lines_cached(&self) -> usize {
        match &self.store {
            Some(Store::Indexed(f)) => f.ends.len(),
            Some(Store::Memory(m)) => m.line_ends.len(),
            None => 0,
        }
    }

    pub fn is_eof(&self) -> bool {
        self.eof
    }

    /// Input bytes through the end of line `n` (its newline included); the
    /// bytes read so far when `n` is past the last cached line.
    pub fn byte_offset_through(&self, n: usize) -> usize {
        match &self.store {
            Some(Store::Indexed(f)) => {
                let i = n.min(f.ends.len());
                if i == 0 { 0 } else { f.ends[i - 1] as usize }
            }
            Some(Store::Memory(m)) => {
                let i = n.min(m.byte_totals.len());
                if i == 0 { 0 } else { m.byte_totals[i - 1] }
            }
            None => 0,
        }
    }

    pub fn total_bytes(&mut self) -> Result<usize, String> {
        self.ensure_full_read()?;
        Ok(self.byte_offset_through(usize::MAX))
    }

    pub fn total_lines(&mut self) -> Result<usize, String> {
        self.ensure_full_read()?;
        Ok(self.lines_cached())
    }

    /// Best-effort "does this look like binary content" check, used to gate
    /// the `"<file>" may be a binary file.  See it anyway?` prompt when `-R`
    /// is not given. Evidence-derived rule (no less source consulted): the
    /// only byte that distinguishes a flagged fixture (`ansi.txt`, several
    /// raw ESC bytes) from an unflagged one containing other control bytes
    /// (`tabs-ctrl.txt`: \x01 \x02 \x07 \x1f, never flagged) is the presence
    /// of ESC (0x1b) in the first lines — see `opt-raw-control-chars-without-R`
    /// vs `default-tabs-and-control-chars` in parity/baseline/.
    pub fn sniff_binary(&mut self) -> Result<bool, String> {
        self.ensure_lines_read(SNIFF_LINES)?;
        let n = self.lines_cached().min(SNIFF_LINES);
        Ok((1..=n).any(|i| self.line(i).is_some_and(|l| l.contains(&0x1b))))
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(unix)]
fn metadata_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn metadata_identity(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Offset at which the line following one that ends at `prev_end` starts.
#[inline]
fn line_start(prev_end: usize) -> usize {
    prev_end.next_multiple_of(LINE_ALIGN)
}

fn describe_io_error(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "No such file or directory".to_string(),
        io::ErrorKind::PermissionDenied => "Permission denied".to_string(),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_file(contents: &[u8]) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "rust-less-test-{}-{}.txt",
            std::process::id(),
            rand_suffix()
        ));
        let mut f = File::create(&path).unwrap();
        f.write_all(contents).unwrap();
        path
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        nanos.wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    #[test]
    fn reads_lines_incrementally() {
        let path = temp_file(b"a\nb\nc\n");
        // Scanned 4 bytes at a time: the first read holds exactly 2 lines.
        let mut buf = Buffer::with_sizes(Source::File(path.clone()), 4, 4);
        buf.ensure_lines_read(2).unwrap();
        assert_eq!(buf.lines_cached(), 2);
        assert_eq!(buf.line(1), Some(&b"a"[..]));
        assert_eq!(buf.line(2), Some(&b"b"[..]));
        assert!(!buf.is_eof());
        buf.ensure_full_read().unwrap();
        assert!(buf.is_eof());
        assert_eq!(buf.lines_cached(), 3);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_file_errors() {
        let mut buf = Buffer::new(Source::File(PathBuf::from(
            "/nonexistent/does-not-exist-rust-less",
        )));
        assert!(buf.ensure_lines_read(1).is_err());
        assert!(buf.ensure_lines_read(0).is_err());
    }

    #[test]
    fn sniff_binary_detects_esc_only() {
        let path = temp_file(b"plain text\x01\x02\x07\x1fwith ctrl\n");
        let mut buf = Buffer::new(Source::File(path.clone()));
        assert!(!buf.sniff_binary().unwrap());
        let _ = std::fs::remove_file(path);

        let path2 = temp_file(b"\x1b[31mred\x1b[0m\n");
        let mut buf2 = Buffer::new(Source::File(path2.clone()));
        assert!(buf2.sniff_binary().unwrap());
        let _ = std::fs::remove_file(path2);
    }

    #[test]
    fn line_access_and_offsets_with_edge_content() {
        // Empty lines, CRLF (CR is content), no trailing newline.
        let path = temp_file(b"\n\nab\r\n\x1bz\nlast");
        // 3-byte scans end exactly after line 3 when 3 lines are asked for.
        let mut buf = Buffer::with_sizes(Source::File(path.clone()), 3, 4);
        assert_eq!(buf.line(1), None);
        assert_eq!(buf.byte_offset_through(1), 0);
        buf.ensure_lines_read(3).unwrap();
        assert_eq!(buf.line(0), None);
        assert_eq!(buf.line(1), Some(&b""[..]));
        assert_eq!(buf.line(2), Some(&b""[..]));
        assert_eq!(buf.line(3), Some(&b"ab\r"[..]));
        assert_eq!(buf.line(4), None);
        assert_eq!(buf.byte_offset_through(2), 2);
        assert_eq!(buf.byte_offset_through(3), 6);
        assert_eq!(buf.byte_offset_through(99), 6);
        assert_eq!(buf.total_lines().unwrap(), 5);
        assert_eq!(buf.line(4), Some(&b"\x1bz"[..]));
        assert_eq!(buf.line(5), Some(&b"last"[..]));
        assert_eq!(buf.line(6), None);
        assert_eq!(buf.byte_offset_through(4), 9);
        assert_eq!(buf.byte_offset_through(5), 13);
        assert_eq!(buf.byte_offset_through(6), 13);
        assert_eq!(buf.total_bytes().unwrap(), 13);
        assert!(buf.sniff_binary().unwrap());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn empty_input_has_no_lines() {
        let path = temp_file(b"");
        let mut buf = Buffer::new(Source::File(path.clone()));
        assert_eq!(buf.total_lines().unwrap(), 0);
        assert_eq!(buf.total_bytes().unwrap(), 0);
        assert_eq!(buf.line(1), None);
        assert!(!buf.sniff_binary().unwrap());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn many_lines_of_varied_length_round_trip() {
        let mut content = Vec::new();
        let mut expected: Vec<Vec<u8>> = Vec::new();
        let mut seed: u32 = 12345;
        for i in 0..3000u32 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let len = (seed >> 16) as usize % 40;
            let line: Vec<u8> = (0..len)
                .map(|j| b'a' + ((i as usize + j) % 26) as u8)
                .collect();
            content.extend_from_slice(&line);
            content.push(b'\n');
            expected.push(line);
        }
        content.extend_from_slice(b"tail");
        expected.push(b"tail".to_vec());
        let path = temp_file(&content);
        let mut buf = Buffer::new(Source::File(path.clone()));
        // Mix incremental and full reads.
        buf.ensure_lines_read(17).unwrap();
        buf.ensure_lines_read(1000).unwrap();
        buf.ensure_full_read().unwrap();
        assert_eq!(buf.lines_cached(), expected.len());
        let mut total = 0;
        for (i, line) in expected.iter().enumerate() {
            let n = i + 1;
            assert_eq!(buf.line(n), Some(line.as_slice()), "line {n}");
            total += line.len() + usize::from(n < expected.len());
            assert_eq!(buf.byte_offset_through(n), total, "offset {n}");
        }
        assert_eq!(buf.total_bytes().unwrap(), content.len());
        let _ = std::fs::remove_file(path);
    }

    /// Content and offsets of every line, by any access order, for the
    /// default sizes and for scan/block sizes far below the line lengths.
    #[test]
    fn indexed_lines_round_trip_across_chunk_and_block_boundaries() {
        let mut content = Vec::new();
        let mut expected: Vec<Vec<u8>> = Vec::new();
        let mut seed: u32 = 99;
        for i in 0..400u32 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            // Mostly short lines, some far longer than a block, some empty.
            let len = match (seed >> 16) % 10 {
                0 => 0,
                1 => 300 + (seed as usize >> 8) % 200,
                _ => (seed >> 20) as usize % 30,
            };
            let line: Vec<u8> = (0..len)
                .map(|j| b'a' + ((i as usize + j) % 26) as u8)
                .collect();
            content.extend_from_slice(&line);
            content.push(b'\n');
            expected.push(line);
        }
        content.extend_from_slice(b"unterminated");
        expected.push(b"unterminated".to_vec());
        let path = temp_file(&content);
        for (scan, block) in [(SCAN_CHUNK, CACHE_BLOCK), (7, 16), (1, 1), (64, 33)] {
            let mut buf = Buffer::with_sizes(Source::File(path.clone()), scan, block);
            buf.ensure_full_read().unwrap();
            assert_eq!(buf.lines_cached(), expected.len());
            // Forward, backward and strided: hits, misses and evictions.
            let n = expected.len();
            let order: Vec<usize> = (1..=n)
                .chain((1..=n).rev())
                .chain((0..n).map(|i| i * 37 % n + 1))
                .collect();
            for i in order {
                assert_eq!(
                    buf.line(i),
                    Some(expected[i - 1].as_slice()),
                    "line {i} scan {scan} block {block}"
                );
            }
            assert_eq!(buf.line(n + 1), None);
            assert_eq!(buf.total_bytes().unwrap(), content.len());
            let mut total = 0;
            for (i, line) in expected.iter().enumerate() {
                total += line.len() + usize::from(i + 1 < n);
                assert_eq!(buf.byte_offset_through(i + 1), total);
            }
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn indexed_reads_stay_lazy_on_a_large_file() {
        let mut content = Vec::new();
        for i in 0..200_000 {
            content.extend_from_slice(format!("line {i}\n").as_bytes());
        }
        let path = temp_file(&content);
        let mut buf = Buffer::new(Source::File(path.clone()));
        buf.ensure_lines_read(10).unwrap();
        assert!(!buf.is_eof());
        assert!(
            buf.byte_offset_through(usize::MAX) <= SCAN_CHUNK,
            "one scan read at most"
        );
        assert_eq!(buf.line(10), Some(&b"line 9"[..]));
        assert_eq!(buf.total_lines().unwrap(), 200_000);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_file_truncated_under_the_pager_yields_short_lines_not_a_crash() {
        let path = temp_file(b"first line\nsecond line\nthird line\n");
        let mut buf = Buffer::with_sizes(Source::File(path.clone()), 64, 8);
        assert_eq!(buf.total_lines().unwrap(), 3);
        assert_eq!(buf.line(1), Some(&b"first line"[..]));
        std::fs::write(&path, b"fir").unwrap();
        // Line 1's first block is cached; lines past the new end read short.
        assert_eq!(buf.line(1), Some(&b"first line"[..]));
        assert_eq!(buf.line(3), Some(&b""[..]));
        assert_eq!(buf.lines_cached(), 3);
        let _ = std::fs::remove_file(path);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_path_is_read_once_into_memory() {
        let path = std::env::temp_dir().join(format!(
            "rust-less-fifo-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        if !made.is_ok_and(|s| s.success()) {
            return; // no mkfifo here
        }
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            std::fs::write(writer_path, b"one\ntwo\nthree").unwrap();
        });
        let mut buf = Buffer::new(Source::File(path.clone()));
        assert_eq!(buf.total_lines().unwrap(), 3);
        assert_eq!(buf.line(1), Some(&b"one"[..]));
        assert_eq!(buf.line(3), Some(&b"three"[..]));
        assert_eq!(buf.total_bytes().unwrap(), 13);
        writer.join().unwrap();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn follow_mode_joins_a_line_split_across_scan_reads() {
        let path = temp_file(b"alpha\nbet");
        let mut buf = Buffer::with_sizes(Source::File(path.clone()), 2, 4);
        buf.set_follow(true);
        assert_eq!(buf.poll_growth().unwrap(), Growth::Appended);
        assert_eq!(buf.lines_cached(), 1, "\"bet\" waits for its newline");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"a\ngamma\n").unwrap();
        assert_eq!(buf.poll_growth().unwrap(), Growth::Appended);
        assert_eq!(buf.line(2), Some(&b"beta"[..]));
        assert_eq!(buf.line(3), Some(&b"gamma"[..]));
        assert_eq!(buf.byte_offset_through(3), 17);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn byte_offset_tracking() {
        let path = temp_file(b"abc\nde\n");
        let mut buf = Buffer::new(Source::File(path.clone()));
        buf.ensure_full_read().unwrap();
        assert_eq!(buf.byte_offset_through(1), 4); // "abc\n"
        assert_eq!(buf.byte_offset_through(2), 7); // "abc\nde\n"
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn follow_mode_holds_an_unfinished_line_and_joins_its_continuation() {
        let path = temp_file(b"one\ntw");
        let mut buf = Buffer::new(Source::File(path.clone()));
        buf.ensure_full_read().unwrap();
        assert_eq!(buf.line(2), Some(&b"tw"[..]), "shown while not following");
        buf.set_follow(true);
        assert_eq!(buf.lines_cached(), 1, "taken back: it may still grow");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"o\nthr").unwrap();
        f.flush().unwrap();
        assert_eq!(buf.poll_growth().unwrap(), Growth::Appended);
        assert_eq!(buf.line(2), Some(&b"two"[..]));
        assert_eq!(buf.lines_cached(), 2, "\"thr\" waits for its newline");
        assert_eq!(buf.poll_growth().unwrap(), Growth::None);
        buf.set_follow(false);
        assert_eq!(
            buf.line(3),
            Some(&b"thr"[..]),
            "shown again once not following"
        );
        assert_eq!(buf.byte_offset_through(3), 11);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn follow_mode_rereads_a_truncated_or_replaced_file() {
        let path = temp_file(b"a\nb\nc\n");
        let mut buf = Buffer::new(Source::File(path.clone()));
        buf.ensure_full_read().unwrap();
        buf.set_follow(true);
        std::fs::write(&path, b"x\n").unwrap();
        assert_eq!(buf.poll_growth().unwrap(), Growth::Reset);
        assert_eq!(buf.lines_cached(), 1);
        assert_eq!(buf.line(1), Some(&b"x"[..]));
        // Replaced by a new file at the same path (rename-style rotation).
        let tmp = path.with_extension("new");
        std::fs::write(&tmp, b"new 1\nnew 2\nnew 3\nnew 4\n").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        assert_eq!(buf.poll_growth().unwrap(), Growth::Reset);
        assert_eq!(buf.lines_cached(), 4);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn stream_reader_waits_for_newlines_and_reports_pending() {
        let (tx, rx) = mpsc::sync_channel(4);
        let mut stream = StreamReader {
            rx,
            chunk: Vec::new(),
            pos: 0,
            scanned: 0,
            closed: false,
        };
        let mut out = Vec::new();
        tx.send(Ok(b"ab".to_vec())).unwrap();
        assert!(matches!(
            stream.read_line(&mut out, Wait::No),
            Ok(ReadOutcome::Pending)
        ));
        assert!(out.is_empty(), "a partial line is not handed out");
        tx.send(Ok(b"c\nd".to_vec())).unwrap();
        assert!(matches!(
            stream.read_line(&mut out, Wait::No),
            Ok(ReadOutcome::Line)
        ));
        assert_eq!(out, b"abc\n");
        out.clear();
        drop(tx);
        assert!(matches!(
            stream.read_line(&mut out, Wait::WhileFlowing),
            Ok(ReadOutcome::Line)
        ));
        assert_eq!(
            out, b"d",
            "the last line needs no newline once the pipe closes"
        );
        assert!(matches!(
            stream.read_line(&mut out, Wait::No),
            Ok(ReadOutcome::Eof)
        ));
    }

    #[test]
    fn reload_reads_a_changed_file_afresh_and_stdin_cannot() {
        let path = temp_file(b"a\nb\n");
        let mut buf = Buffer::new(Source::File(path.clone()));
        assert_eq!(buf.total_lines().unwrap(), 2);
        std::fs::write(&path, b"x\n").unwrap();
        assert!(buf.reload());
        assert_eq!(buf.path(), Some(&path));
        assert_eq!(buf.total_lines().unwrap(), 1);
        assert_eq!(buf.line(1), Some(&b"x"[..]));
        assert!(!Buffer::new(Source::Stdin).reload());
        let _ = std::fs::remove_file(path);
    }
}
