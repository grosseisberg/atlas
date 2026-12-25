//! zsync delta updates: find the blocks of the new AppImage that the
//! installed file already contains, so only the rest has to be downloaded.
//!
//! A `.zsync` control file (format 0.6.2) is a text header followed by one
//! entry per block of the target file: the last `rsum_bytes` bytes of the
//! rolling checksum (big endian) and the first `checksum_bytes` bytes of the
//! block's MD4. The final block is padded with zeros before hashing.
//! `seq_matches = 2` means a block only counts when the next block matches
//! too; the weak checksums of both blocks are then looked up together.
//!
//! Nothing here is trusted on its own: the assembled file is checked against
//! the SHA-1 from the header before it replaces the installed one.

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;

use md4::{Digest, Md4};

use crate::error::{AtlasError, Result};

/// Bits of the pre-filter that rejects most positions before the hash map
/// lookup (2^20 bits = 128 KiB).
const FILTER_BITS: u32 = 20;

/// Bytes read from the old file at a time while scanning.
const READ_CHUNK: usize = 4 << 20;

/// Block table of a `.zsync` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlFile {
    /// Block size in bytes (a power of two).
    pub blocksize: usize,
    /// Length of the target file in bytes.
    pub length: u64,
    seq_matches: usize,
    rsum_mask: u32,
    checksum_bytes: usize,
    blocks: Vec<BlockSum>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockSum {
    rsum: u32,
    checksum: [u8; 16],
}

impl ControlFile {
    /// Parses the block table of a `.zsync` file; `None` when the file has
    /// none or it is malformed (the update then downloads the whole file).
    pub fn parse(body: &[u8]) -> Option<Self> {
        let end = body.windows(2).position(|w| w == b"\n\n")?;
        let head = String::from_utf8_lossy(&body[..end]);
        let mut blocksize = None;
        let mut length = None;
        let mut hash_lengths = None;
        for line in head.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "Blocksize" => blocksize = value.parse::<usize>().ok(),
                "Length" => length = value.parse::<u64>().ok(),
                "Hash-Lengths" => {
                    let parts: Vec<usize> = value
                        .split(',')
                        .filter_map(|p| p.trim().parse().ok())
                        .collect();
                    if let [seq, rsum, checksum] = parts[..] {
                        hash_lengths = Some((seq, rsum, checksum));
                    }
                }
                _ => {}
            }
        }
        let blocksize = blocksize.filter(|b| b.is_power_of_two() && (64..=1 << 24).contains(b))?;
        let length = length.filter(|l| *l > 0)?;
        let (seq_matches, rsum_bytes, checksum_bytes) = hash_lengths.unwrap_or((1, 4, 16));
        if !(1..=2).contains(&seq_matches)
            || !(1..=4).contains(&rsum_bytes)
            || !(1..=16).contains(&checksum_bytes)
        {
            return None;
        }
        let count = usize::try_from(length.div_ceil(blocksize as u64)).ok()?;
        let entry = rsum_bytes + checksum_bytes;
        let table = &body[end + 2..];
        if table.len() < count.checked_mul(entry)? {
            return None;
        }
        let blocks = table
            .chunks_exact(entry)
            .take(count)
            .map(|e| {
                let rsum = e[..rsum_bytes]
                    .iter()
                    .fold(0u32, |acc, b| (acc << 8) | u32::from(*b));
                let mut checksum = [0u8; 16];
                checksum[..checksum_bytes].copy_from_slice(&e[rsum_bytes..]);
                BlockSum { rsum, checksum }
            })
            .collect();
        Some(Self {
            blocksize,
            length,
            seq_matches,
            rsum_mask: mask(rsum_bytes),
            checksum_bytes,
            blocks,
        })
    }

    /// Number of blocks in the target file.
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Byte range of block `index` in the target file.
    fn block_range(&self, index: usize) -> Range<u64> {
        let start = index as u64 * self.blocksize as u64;
        start..(start + self.blocksize as u64).min(self.length)
    }

    /// Lookup key of the weak checksum(s) starting at block `index`.
    fn key(&self, index: usize) -> u64 {
        let first = u64::from(self.blocks[index].rsum);
        if self.seq_matches > 1 {
            (first << 32) | u64::from(self.blocks[index + 1].rsum)
        } else {
            first
        }
    }

    fn strong_matches(&self, index: usize, digest: &[u8]) -> bool {
        self.blocks[index].checksum[..self.checksum_bytes] == digest[..self.checksum_bytes]
    }
}

fn mask(bytes: usize) -> u32 {
    if bytes >= 4 {
        u32::MAX
    } else {
        (1u32 << (8 * bytes)) - 1
    }
}

/// The rolling checksum of zsync (an rsync variant): `a` is the byte sum,
/// `b` weights each byte by its distance from the end of the block.
#[derive(Debug, Clone, Copy)]
struct Rsum {
    a: u16,
    b: u16,
}

impl Rsum {
    fn of(block: &[u8]) -> Self {
        let mut a = 0u16;
        let mut b = 0u16;
        let len = block.len();
        for (i, c) in block.iter().enumerate() {
            let c = u16::from(*c);
            a = a.wrapping_add(c);
            b = b.wrapping_add(((len - i) as u16).wrapping_mul(c));
        }
        Self { a, b }
    }

    /// Slides the window one byte: `old` leaves, `new` enters.
    fn roll(&mut self, old: u8, new: u8, shift: u32) {
        self.a = self
            .a
            .wrapping_add(u16::from(new))
            .wrapping_sub(u16::from(old));
        self.b = self
            .b
            .wrapping_add(self.a)
            .wrapping_sub(((u32::from(old) << shift) & 0xffff) as u16);
    }

    fn value(self, mask: u32) -> u32 {
        ((u32::from(self.a) << 16) | u32::from(self.b)) & mask
    }
}

fn md4(block: &[u8]) -> [u8; 16] {
    Md4::digest(block).into()
}

/// A sliding view over a file, refilled in large chunks.
struct Window {
    file: File,
    /// File offset of `buf[0]`.
    base: u64,
    buf: Vec<u8>,
    eof: bool,
}

impl Window {
    /// Makes `[pos, pos + len)` available; `false` at the end of the file.
    fn ensure(&mut self, pos: u64, len: usize, path: &Path) -> Result<bool> {
        let start = (pos - self.base) as usize;
        if start + len <= self.buf.len() {
            return Ok(true);
        }
        self.buf.drain(..start.min(self.buf.len()));
        self.base = pos;
        while self.buf.len() < len && !self.eof {
            let filled = self.buf.len();
            self.buf.resize(filled + READ_CHUNK.max(len), 0);
            let n = loop {
                match self.file.read(&mut self.buf[filled..]) {
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    other => break other.map_err(|e| AtlasError::io(path, e))?,
                }
            };
            self.buf.truncate(filled + n);
            self.eof = n == 0;
        }
        Ok(self.buf.len() >= len)
    }

    fn slice(&self, pos: u64, len: usize) -> &[u8] {
        let start = (pos - self.base) as usize;
        &self.buf[start..start + len]
    }
}

/// For every block of the target, the offset in `old` holding the same
/// bytes, if any.
pub fn find_matches(control: &ControlFile, old: &Path) -> Result<Vec<Option<u64>>> {
    let count = control.block_count();
    let mut sources = vec![None; count];
    let seq = control.seq_matches;
    if count < seq {
        return Ok(sources);
    }
    let bs = control.blocksize;
    let shift = bs.trailing_zeros();
    let mut candidates: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut filter = vec![0u64; 1 << (FILTER_BITS - 6)];
    for index in 0..=count - seq {
        let key = control.key(index);
        candidates.entry(key).or_default().push(index);
        let bit = filter_bit(key);
        filter[bit / 64] |= 1 << (bit % 64);
    }

    let file = File::open(old).map_err(|e| AtlasError::io(old, e))?;
    let mut window = Window {
        file,
        base: 0,
        buf: Vec::new(),
        eof: false,
    };
    let span = bs * seq;
    let mut pos = 0u64;
    // `None` forces a fresh computation at `pos`.
    let mut sums: Option<[Rsum; 2]> = None;
    // One extra byte is kept available for the next roll.
    while window.ensure(pos, span, old)? {
        let [first, second] = *sums.get_or_insert_with(|| {
            let data = window.slice(pos, span);
            let first = Rsum::of(&data[..bs]);
            let second = if seq > 1 {
                Rsum::of(&data[bs..])
            } else {
                first
            };
            [first, second]
        });
        let key = if seq > 1 {
            (u64::from(first.value(control.rsum_mask)) << 32)
                | u64::from(second.value(control.rsum_mask))
        } else {
            u64::from(first.value(control.rsum_mask))
        };
        let bit = filter_bit(key);
        let mut matched = false;
        let ids = (filter[bit / 64] & (1 << (bit % 64)) != 0)
            .then(|| candidates.get(&key))
            .flatten();
        if let Some(ids) = ids {
            let data = window.slice(pos, span);
            let digest = md4(&data[..bs]);
            let next = (seq > 1).then(|| md4(&data[bs..]));
            for &id in ids {
                let ok = control.strong_matches(id, &digest)
                    && next.is_none_or(|d| control.strong_matches(id + 1, &d));
                if ok {
                    sources[id] = Some(pos);
                    if seq > 1 {
                        sources[id + 1] = Some(pos + bs as u64);
                    }
                    matched = true;
                }
            }
        }
        if matched {
            pos += bs as u64;
            sums = None;
            continue;
        }
        if !window.ensure(pos, span + 1, old)? {
            break;
        }
        let data = window.slice(pos, span + 1);
        let (out, mid, inn) = (data[0], data[bs], data[span]);
        if let Some([first, second]) = sums.as_mut() {
            first.roll(out, mid, shift);
            if seq > 1 {
                second.roll(mid, inn, shift);
            }
        }
        pos += 1;
    }
    Ok(sources)
}

fn filter_bit(key: u64) -> usize {
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - FILTER_BITS)) as usize
}

/// Byte ranges of the target that must be downloaded. Ranges closer than
/// `max_gap` are merged (re-downloading known bytes costs less than another
/// request); ranges are split at `max_len`.
pub fn missing_ranges(
    control: &ControlFile,
    sources: &[Option<u64>],
    max_gap: u64,
    max_len: u64,
) -> Vec<Range<u64>> {
    let mut merged: Vec<Range<u64>> = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        if source.is_some() {
            continue;
        }
        let range = control.block_range(index);
        match merged.last_mut() {
            Some(last) if range.start <= last.end + max_gap => last.end = range.end,
            _ => merged.push(range),
        }
    }
    let mut split = Vec::with_capacity(merged.len());
    for range in merged {
        let mut start = range.start;
        while start < range.end {
            let end = (start + max_len.max(1)).min(range.end);
            split.push(start..end);
            start = end;
        }
    }
    split
}

/// Creates `dest` with the target length and copies the known blocks from
/// `old` into place. Returns the number of bytes copied.
pub fn write_known(
    control: &ControlFile,
    sources: &[Option<u64>],
    old: &Path,
    dest: &Path,
) -> Result<u64> {
    let old_file = File::open(old).map_err(|e| AtlasError::io(old, e))?;
    let out = File::create(dest).map_err(|e| AtlasError::io(dest, e))?;
    out.set_len(control.length)
        .map_err(|e| AtlasError::io(dest, e))?;
    let mut buf = vec![0u8; control.blocksize];
    let mut copied = 0;
    for (index, source) in sources.iter().enumerate() {
        let Some(offset) = source else {
            continue;
        };
        let range = control.block_range(index);
        let len = (range.end - range.start) as usize;
        old_file
            .read_exact_at(&mut buf[..len], *offset)
            .map_err(|e| AtlasError::io(old, e))?;
        out.write_all_at(&buf[..len], range.start)
            .map_err(|e| AtlasError::io(dest, e))?;
        copied += len as u64;
    }
    Ok(copied)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a `.zsync` control file for `target` like `zsyncmake` does.
    pub(crate) fn make(
        target: &[u8],
        blocksize: usize,
        seq: usize,
        rsum_bytes: usize,
        checksum_bytes: usize,
        url: &str,
        sha1: &str,
    ) -> Vec<u8> {
        let filename = url.rsplit('/').next().unwrap_or(url);
        let mut out = format!(
            "zsync: 0.6.2\nFilename: {filename}\nBlocksize: {blocksize}\nLength: {}\n\
             Hash-Lengths: {seq},{rsum_bytes},{checksum_bytes}\nURL: {url}\nSHA-1: {sha1}\n\n",
            target.len()
        )
        .into_bytes();
        for chunk in target.chunks(blocksize) {
            let mut block = chunk.to_vec();
            block.resize(blocksize, 0);
            let r = Rsum::of(&block);
            let full = ((u32::from(r.a) << 16) | u32::from(r.b)).to_be_bytes();
            out.extend_from_slice(&full[4 - rsum_bytes..]);
            out.extend_from_slice(&md4(&block)[..checksum_bytes]);
        }
        out
    }

    /// Deterministic pseudo-random bytes.
    pub(crate) fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect()
    }

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// Rebuilds the target from the old file plus downloaded ranges.
    fn rebuild(old: &[u8], target: &[u8], blocksize: usize, seq: usize, rsum: usize) -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let body = make(target, blocksize, seq, rsum, 8, "x", "0");
        let control = ControlFile::parse(&body).unwrap();
        let old_path = write(dir.path(), "old", old);
        let sources = find_matches(&control, &old_path).unwrap();
        let dest = dir.path().join("new");
        let copied = write_known(&control, &sources, &old_path, &dest).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&dest).unwrap();
        for range in missing_ranges(&control, &sources, 0, 1 << 20) {
            let bytes = &target[range.start as usize..range.end as usize];
            file.write_all_at(bytes, range.start).unwrap();
        }
        assert_eq!(std::fs::read(&dest).unwrap(), target);
        copied
    }

    #[test]
    fn parses_the_block_table() {
        let target = noise(5000, 1);
        let body = make(&target, 1024, 2, 3, 5, "u", "s");
        let control = ControlFile::parse(&body).unwrap();
        assert_eq!(control.blocksize, 1024);
        assert_eq!(control.length, 5000);
        assert_eq!(control.block_count(), 5);
        assert_eq!(control.rsum_mask, 0x00ff_ffff);
        assert_eq!(control.block_range(4), 4096..5000);
        // Truncated tables and headers without a block size are rejected.
        assert!(ControlFile::parse(&body[..body.len() - 1]).is_none());
        assert!(ControlFile::parse(b"zsync: 0.6.2\nSHA-1: x\n\n").is_none());
    }

    #[test]
    fn rolling_checksum_equals_fresh_computation() {
        let data = noise(600, 2);
        let bs = 256;
        let mut sum = Rsum::of(&data[..bs]);
        for pos in 1..data.len() - bs {
            sum.roll(data[pos - 1], data[pos - 1 + bs], bs.trailing_zeros());
            let fresh = Rsum::of(&data[pos..pos + bs]);
            assert_eq!((sum.a, sum.b), (fresh.a, fresh.b), "at {pos}");
        }
    }

    #[test]
    fn reuses_shifted_blocks() {
        // The new version inserts bytes at the front and changes the middle.
        let old = noise(64 * 1024, 3);
        let mut target = b"new header".to_vec();
        target.extend_from_slice(&old[..30_000]);
        target.extend_from_slice(&noise(3000, 4));
        target.extend_from_slice(&old[33_000..]);
        for (seq, rsum) in [(1, 4), (2, 2), (2, 3)] {
            let copied = rebuild(&old, &target, 1024, seq, rsum);
            assert!(copied > 50_000, "seq {seq}: copied only {copied}");
        }
    }

    #[test]
    fn unrelated_files_share_nothing() {
        let old = noise(20_000, 5);
        let target = noise(20_000, 6);
        assert_eq!(rebuild(&old, &target, 1024, 2, 2), 0);
        // An empty old file works as well.
        assert_eq!(rebuild(&[], &target, 1024, 1, 4), 0);
    }

    #[test]
    fn identical_files_are_copied_whole() {
        let old = noise(10_000, 7);
        assert_eq!(rebuild(&old, &old, 2048, 2, 3), 10_000 - 10_000 % 2048);
    }

    #[test]
    fn ranges_merge_and_split() {
        let target = noise(10 * 1024, 8);
        let control = ControlFile::parse(&make(&target, 1024, 1, 4, 16, "u", "s")).unwrap();
        let mut sources = vec![Some(0); 10];
        for missing in [0, 1, 3, 9] {
            sources[missing] = None;
        }
        assert_eq!(
            missing_ranges(&control, &sources, 0, 1 << 20),
            [0..2048, 3072..4096, 9216..10240]
        );
        assert_eq!(
            missing_ranges(&control, &sources, 1024, 1 << 20),
            [0..4096, 9216..10240]
        );
        assert_eq!(
            missing_ranges(&control, &sources, 1024, 1500),
            [0..1500, 1500..3000, 3000..4096, 9216..10240]
        );
    }
}
