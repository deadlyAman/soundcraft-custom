//! The `.ptx` container: what the header allows, unscrambling, and the tree of blocks.
//!
//! Header: byte 0 is the container format number (3), then 16 bytes [`MAGIC`], byte 0x11 the byte
//! order (0 little-endian), byte 0x12 the scrambling type (0 none, 5 the XOR [`crate::ptx::decode`]
//! undoes), and from 0x14 the blocks: `0x5a`, u16 version, u32 size, then `size` bytes, whose
//! first u16 is the content type and which may hold nested blocks and plain data. The first block
//! (version 1, size 4) is only a file offset to the session's index.

use std::collections::{BTreeMap, BTreeSet, HashMap};

/// The ASCII bytes at 0x01 of every session.
const MAGIC: &[u8; 16] = b"0010111100101011";
/// The only container format read.
const FORMAT: u8 = 3;
/// Where the first block sits, and where the index block it holds ends.
const FIRST: usize = 0x14;
const AFTER_INDEX: usize = FIRST + 11;
/// Block versions seen go up to 57; a "block" whose version is past this is a `0x5a` byte in plain
/// data that happens to be followed by a size that fits.
const MAX_VERSION: u64 = 255;
/// "No parent" in the tree.
const ROOT: usize = usize::MAX;

/// Why a file can't be read as a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerError {
    NotASession,
    TooNew(u8),
    TooOld(u8),
    /// A scrambling type that exists but isn't read, and whether the file is big-endian.
    Scrambling(u8, bool),
    InvalidScrambling(u8),
    BigEndian,
    Damaged,
}

impl std::fmt::Display for ContainerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::NotASession => f.write_str("not a ptx session (the file signature is missing)"),
            Self::TooNew(n) => write!(f, "written in a newer session format (container {n}; only {FORMAT} is read)"),
            Self::TooOld(n) => write!(f, "the session format is too old (container {n}; only {FORMAT} is read)"),
            Self::Scrambling(n, big) => {
                let order = if big { ", big-endian, as older .ptf sessions are" } else { "" };
                write!(f, "unsupported ptx session (scrambling type {n}{order}). Save it as a newer .ptx session and open that")
            }
            Self::InvalidScrambling(n) => write!(f, "damaged or not a session (scrambling type {n} does not exist)"),
            Self::BigEndian => f.write_str("unsupported ptx session (big-endian). Save it as a newer .ptx session and open that"),
            Self::Damaged => f.write_str("damaged session (its first block can't be read)"),
        }
    }
}

/// The session's bytes, unscrambled, or why it isn't one that can be read.
pub fn open(raw: &[u8]) -> Result<Vec<u8>, ContainerError> {
    if !has_header(raw) {
        return Err(ContainerError::NotASession);
    }
    let (Some(&format), Some(&order), Some(&scrambling)) = (raw.first(), raw.get(0x11), raw.get(0x12)) else {
        return Err(ContainerError::NotASession);
    };
    if format > FORMAT {
        return Err(ContainerError::TooNew(format));
    }
    if format < FORMAT {
        return Err(ContainerError::TooOld(format));
    }
    let big = order != 0;
    let b = match scrambling {
        0 | 5 if big => return Err(ContainerError::BigEndian),
        0 => raw.to_vec(),
        5 => crate::ptx::decode(raw),
        1..=7 => return Err(ContainerError::Scrambling(scrambling, big)),
        _ => return Err(ContainerError::InvalidScrambling(scrambling)),
    };
    // Version 1, size 4.
    if b.get(FIRST..FIRST + 7) != Some(&[0x5a, 1, 0, 4, 0, 0, 0][..]) {
        return Err(ContainerError::Damaged);
    }
    Ok(b)
}

fn has_header(b: &[u8]) -> bool {
    b.get(1..17) == Some(&MAGIC[..])
}

/// Bytes read in the session's byte order. Reads past the end give `None`.
#[derive(Debug, Clone, Copy)]
pub struct Bytes<'a> {
    pub b: &'a [u8],
    pub big: bool,
}

impl<'a> Bytes<'a> {
    /// Little-endian bytes.
    pub fn le(b: &'a [u8]) -> Self {
        Bytes { b, big: false }
    }

    pub fn get(self, at: usize, len: usize) -> Option<&'a [u8]> {
        self.b.get(at..at.checked_add(len)?)
    }

    pub fn byte(self, at: usize) -> Option<u8> {
        self.b.get(at).copied()
    }

    /// An unsigned integer of `width` (up to 8) bytes.
    pub fn uint(self, at: usize, width: usize) -> Option<u64> {
        let bytes = self.get(at, width)?;
        let add = |v: u64, &x: &u8| (v << 8) | u64::from(x);
        Some(if self.big { bytes.iter().fold(0, add) } else { bytes.iter().rev().fold(0, add) })
    }

    pub fn usize(self, at: usize, width: usize) -> Option<usize> {
        usize::try_from(self.uint(at, width)?).ok()
    }

    pub fn i32(self, at: usize) -> Option<i32> {
        self.uint(at, 4).and_then(|v| u32::try_from(v).ok()).map(u32::cast_signed)
    }

    pub fn i16(self, at: usize) -> Option<i16> {
        self.uint(at, 2).and_then(|v| u16::try_from(v).ok()).map(u16::cast_signed)
    }

    /// The length-prefixed name at `at`, and where it ends.
    pub fn name(self, at: usize) -> Option<(String, usize)> {
        let n = self.usize(at, 4).filter(|&n| n <= 1024)?;
        let bytes = self.get(at.checked_add(4)?, n)?;
        Some((String::from_utf8_lossy(bytes).into_owned(), at + 4 + n))
    }
}

/// One block: `start..end` covers its 7-byte header and `size` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub start: usize,
    pub end: usize,
    pub kind: u16,
    pub version: u16,
    /// Index of the enclosing block, and of the first block after this one's descendants.
    parent: usize,
    next: usize,
}

/// Every block of a session, found in one pass.
#[derive(Debug)]
pub struct Blocks<'a> {
    bytes: Bytes<'a>,
    /// In file order (a block before the blocks inside it).
    all: Vec<Block>,
    /// Block starts by content type, in file order.
    kinds: HashMap<u16, Vec<usize>>,
    /// Where the chain of top-level blocks breaks, in a file with a header that doesn't run
    /// block to block to its end (truncated or damaged).
    pub broken_at: Option<usize>,
}

impl<'a> Blocks<'a> {
    /// Walks the blocks of unscrambled session bytes by their sizes. A block's bytes can hold plain
    /// data between its blocks, so bytes that don't start a block that fits are stepped over, here
    /// and at the top level (what follows a damaged stretch is still found). The walk goes on at
    /// each block's end and never reads past it.
    pub fn new(b: &'a [u8]) -> Self {
        let header = has_header(b);
        let bytes = Bytes { b, big: header && b.get(0x11).is_some_and(|&o| o != 0) };
        let index = header && bytes.byte(FIRST) == Some(0x5a) && bytes.uint(FIRST + 3, 4) == Some(4);
        let mut all: Vec<Block> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        let mut i = if index { AFTER_INDEX } else { 0 };
        loop {
            let limit = open.last().and_then(|&p| all.get(p)).map_or(b.len(), |p| p.end);
            // A block needs its header and content type: 9 bytes.
            if i.saturating_add(9) > limit {
                let Some(done) = open.pop() else { break };
                let next = all.len();
                if let Some(d) = all.get_mut(done) {
                    d.next = next;
                    i = d.end;
                }
                continue;
            }
            match block_at(bytes, i, limit) {
                Some(mut found) => {
                    found.parent = open.last().copied().unwrap_or(ROOT);
                    open.push(all.len());
                    all.push(found);
                    i += 9;
                }
                None => i += 1,
            }
        }
        let mut kinds: HashMap<u16, Vec<usize>> = HashMap::new();
        for x in &all {
            kinds.entry(x.kind).or_default().push(x.start);
        }
        let broken_at = if index { broken_chain(bytes) } else { None };
        Blocks { bytes, all, kinds, broken_at }
    }

    /// The whole session.
    pub fn bytes(&self) -> Bytes<'a> {
        self.bytes
    }

    /// The session cut off at the end of the block at `start` (offsets stay file offsets), so
    /// reading a block's fields can't run into what follows it. Empty when no block starts there.
    pub fn upto(&self, start: usize) -> Bytes<'a> {
        let end = self.at(start).map_or(0, |x| x.end);
        Bytes { b: self.bytes.b.get(..end).unwrap_or_default(), big: self.bytes.big }
    }

    fn index(&self, start: usize) -> Option<usize> {
        self.all.binary_search_by_key(&start, |x| x.start).ok()
    }

    /// The block starting at `start`.
    pub fn at(&self, start: usize) -> Option<Block> {
        self.all.get(self.index(start)?).copied()
    }

    /// Where the blocks of content type `kind` start, in file order.
    pub fn of(&self, kind: u16) -> &[usize] {
        self.kinds.get(&kind).map_or(&[], Vec::as_slice)
    }

    /// The first block of type `kind` inside `from..to` (past `from`).
    pub fn first_within(&self, kind: u16, from: usize, to: usize) -> Option<usize> {
        let list = self.of(kind);
        list.get(list.partition_point(|&s| s <= from)).copied().filter(|&s| s < to)
    }

    /// The blocks directly inside the block at `start`.
    pub fn children(&self, start: usize) -> impl Iterator<Item = Block> + '_ {
        let (mut i, stop) = self.index(start).and_then(|i| Some((i + 1, self.all.get(i)?.next))).unwrap_or((0, 0));
        std::iter::from_fn(move || {
            let child = *self.all.get(i).filter(|_| i < stop)?;
            i = child.next;
            Some(child)
        })
    }

    /// The blocks around the block at `start`, innermost first.
    pub fn ancestors(&self, start: usize) -> impl Iterator<Item = Block> + '_ {
        let mut up = self.index(start).and_then(|i| self.all.get(i)).map_or(ROOT, |x| x.parent);
        std::iter::from_fn(move || {
            let x = *self.all.get(up)?;
            up = x.parent;
            Some(x)
        })
    }

    /// The block versions seen, by content type.
    pub fn versions(&self) -> BTreeMap<u16, BTreeSet<u16>> {
        let mut out: BTreeMap<u16, BTreeSet<u16>> = BTreeMap::new();
        for x in &self.all {
            out.entry(x.kind).or_default().insert(x.version);
        }
        out
    }
}

/// The block starting at `i`, if one that fits before `limit` does.
fn block_at(b: Bytes<'_>, i: usize, limit: usize) -> Option<Block> {
    if b.byte(i) != Some(0x5a) {
        return None;
    }
    let version = b.uint(i + 1, 2).filter(|&v| v <= MAX_VERSION)?;
    let size = b.usize(i + 3, 4).filter(|&n| n >= 2)?;
    let end = i.checked_add(7)?.checked_add(size).filter(|&e| e <= limit)?;
    let kind = u16::try_from(b.uint(i + 7, 2)?).ok()?;
    Some(Block { start: i, end, kind, version: u16::try_from(version).ok()?, parent: ROOT, next: 0 })
}

/// Follows the top-level blocks from the first one; where they stop short of the file's end.
fn broken_chain(b: Bytes<'_>) -> Option<usize> {
    let mut i = FIRST;
    while i < b.b.len() {
        let end = (b.byte(i) == Some(0x5a)).then(|| b.usize(i + 3, 4)).flatten().and_then(|n| i.checked_add(7)?.checked_add(n));
        match end.filter(|&e| e <= b.b.len()) {
            Some(e) => i = e,
            None => return Some(i),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(big: bool, version: u16, kind: u16, payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 2).unwrap();
        let mut v = vec![0x5a];
        if big {
            v.extend(version.to_be_bytes());
            v.extend(size.to_be_bytes());
            v.extend(kind.to_be_bytes());
        } else {
            v.extend(version.to_le_bytes());
            v.extend(size.to_le_bytes());
            v.extend(kind.to_le_bytes());
        }
        v.extend_from_slice(payload);
        v
    }

    /// An unscrambled session file: header, index block, then `blocks`.
    fn file(format: u8, order: u8, scrambling: u8, blocks: &[u8]) -> Vec<u8> {
        let mut v = vec![format];
        v.extend_from_slice(MAGIC);
        v.extend([order, scrambling, 0]);
        // The index's offset spells content type 0x1052: it must not count as a block of that type.
        v.extend([0x5a, 1, 0, 4, 0, 0, 0, 0x52, 0x10, 0, 0]);
        v.extend_from_slice(blocks);
        v
    }

    #[test]
    fn the_header_says_what_can_be_read() {
        use ContainerError as E;
        let good = file(3, 0, 0, &block(false, 2, 0x1052, &[0; 4]));
        assert_eq!(open(&good), Ok(good.clone()));
        assert_eq!(open(b"RIFF....WAVE"), Err(E::NotASession));
        assert_eq!(open(&[]), Err(E::NotASession));
        assert_eq!(open(&file(4, 0, 5, &[])), Err(E::TooNew(4)));
        assert_eq!(open(&file(2, 0, 5, &[])), Err(E::TooOld(2)));
        assert_eq!(open(&file(3, 1, 1, &[])), Err(E::Scrambling(1, true)));
        assert_eq!(open(&file(3, 0, 3, &[])), Err(E::Scrambling(3, false)));
        assert_eq!(open(&file(3, 0, 8, &[])), Err(E::InvalidScrambling(8)));
        assert_eq!(open(&file(3, 1, 0, &[])), Err(E::BigEndian));
        let mut bad = good.clone();
        bad[FIRST] = 0;
        assert_eq!(open(&bad), Err(E::Damaged));
        assert!(E::Scrambling(1, true).to_string().contains(".ptf"));
    }

    #[test]
    fn a_scrambled_session_opens() {
        let mut plain = file(3, 0, 5, &block(false, 2, 0x1052, &vec![0; 9000]));
        let want = plain.clone();
        for (i, x) in plain.iter_mut().enumerate().skip(4096) {
            *x ^= ((i >> 12) as u8).wrapping_mul(0x35);
        }
        assert_eq!(open(&plain), Ok(want));
    }

    #[test]
    fn blocks_nest_and_data_between_them_is_stepped_over() {
        let inner = block(false, 7, 0x104f, &[1, 2, 3]);
        let mut payload = vec![9, 0x5a, 0xff, 0xff, 1, 0, 0, 0];
        payload.extend(&inner);
        payload.extend([0, 0]);
        payload.extend(block(false, 8, 0x104f, &[]));
        let outer = block(false, 2, 0x1052, &payload);
        let b = file(3, 0, 0, &[outer.clone(), block(false, 1, 0x2000, &[])].concat());
        let t = Blocks::new(&b);
        assert_eq!(t.broken_at, None);
        assert_eq!(t.of(0x1052), [AFTER_INDEX], "the index block is not a block of the type its offset spells");
        let kids: Vec<Block> = t.children(AFTER_INDEX).collect();
        assert_eq!(kids.iter().map(|k| (k.kind, k.version)).collect::<Vec<_>>(), [(0x104f, 7), (0x104f, 8)]);
        assert_eq!(t.ancestors(kids[1].start).map(|x| x.kind).collect::<Vec<_>>(), [0x1052]);
        assert_eq!(t.first_within(0x104f, AFTER_INDEX, kids[0].end), Some(kids[0].start));
        assert_eq!(t.first_within(0x2000, AFTER_INDEX, AFTER_INDEX + outer.len()), None);
        assert_eq!(t.of(0x2000), [AFTER_INDEX + outer.len()]);
        assert_eq!(t.versions().get(&0x104f), Some(&BTreeSet::from([7, 8])));
        assert_eq!(t.upto(kids[0].start).b.len(), kids[0].end);
    }

    /// A block can't reach past the one around it, and a truncated file says where it breaks while
    /// the whole blocks inside the cut one are still found.
    #[test]
    fn sizes_are_bounded_and_truncation_is_noticed() {
        let mut liar = block(false, 1, 0x104f, &[0; 4]);
        liar[3] = 200;
        let b = block(false, 1, 0x1052, &liar);
        let t = Blocks::new(&b);
        assert_eq!((t.of(0x104f).len(), t.of(0x1052).len()), (0, 1));
        let mut cut = file(3, 0, 0, &block(false, 2, 0x1052, &[block(false, 8, 0x104f, &[0; 4]), vec![0; 40]].concat()));
        cut.truncate(cut.len() - 20);
        let t = Blocks::new(&cut);
        assert_eq!(t.broken_at, Some(AFTER_INDEX));
        assert_eq!(t.of(0x104f).len(), 1);
    }

    #[test]
    fn big_endian_sizes_and_versions_are_read_in_that_order() {
        let mut b = file(3, 1, 0, &block(true, 12, 0x1007, &[0, 0, 0, 3, b'a', b'b', b'c']));
        // The index block's size in the file's order.
        b.splice(FIRST..AFTER_INDEX, [0x5a, 0, 1, 0, 0, 0, 4, 0, 0, 0, 0]);
        let t = Blocks::new(&b);
        assert!(t.bytes().big);
        let at = t.of(0x1007)[0];
        assert_eq!(t.at(at).map(|x| x.version), Some(12));
        assert_eq!(t.upto(at).name(at + 9).map(|n| n.0), Some("abc".to_string()));
    }
}
