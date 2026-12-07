//! The session's media: audio files, and the clips cut from them.

use crate::ptx::PtxClip;
use crate::ptx_blocks::Blocks;

/// The audio file list (versions 2 and 3): u32 file count, then a [`FILE_NAMES`] block and one
/// description block per file.
pub(crate) const FILE_LIST: u16 = 0x1004;
/// u32 record count, then per record u8 kind (0 volume, 1 folder, [`FILE_RECORD`] file), u32, a
/// u32-length name and four more bytes (a file's type, often `EVAW`, sometimes zero).
pub(crate) const FILE_NAMES: u16 = 0x103a;
const FILE_RECORD: u8 = 2;
const FILE_TYPES: [&[u8; 4]; 4] = [b"EVAW", b"FFIA", b"WAVE", b"AIFF"];
/// The audio clip list: one [`CLIP_ENTRY`] per clip, each holding its [`CLIP_DEF`] and then its
/// file index. Placements index this list only: clip groups and other kinds of clip have
/// definitions of their own in other lists, some of them earlier in the file.
pub(crate) const CLIP_LIST: u16 = 0x262a;
pub(crate) const CLIP_ENTRY: u16 = 0x2629;
pub(crate) const CLIP_DEF: u16 = 0x2628;

/// The audio file names, in the order clips index them: the file records of the name table, as
/// many as the list's own count. A table that doesn't read that way is searched for typed names.
pub fn files(d: &Blocks) -> Vec<String> {
    let Some(list) = d.of(FILE_LIST).first().and_then(|&i| d.at(i)) else { return Vec::new() };
    let count = d.upto(list.start).usize(list.start + 9, 4);
    named_files(d, list.start).filter(|f| Some(f.len()) == count).unwrap_or_else(|| typed_names(d, list.start, list.end))
}

fn named_files(d: &Blocks, list: usize) -> Option<Vec<String>> {
    let table = d.children(list).find(|c| c.kind == FILE_NAMES)?;
    let b = d.upto(table.start);
    let records = b.usize(table.start + 9, 4)?;
    let mut at = table.start + 13;
    let mut out = Vec::new();
    // Each pass reads at least 13 bytes, so a false count ends at the table's end.
    for _ in 0..records {
        let kind = b.byte(at)?;
        let (name, end) = b.name(at.checked_add(5)?)?;
        b.get(end, 4)?;
        if kind == FILE_RECORD {
            out.push(name);
        }
        at = end + 4;
    }
    Some(out)
}

/// Every name in `start..end` that is followed by an audio file type.
fn typed_names(d: &Blocks, start: usize, end: usize) -> Vec<String> {
    let b = d.upto(start);
    let mut out = Vec::new();
    let mut i = start + 9;
    while i + 8 <= end {
        match b.name(i).filter(|(n, e)| !n.is_empty() && b.get(*e, 4).is_some_and(|t| FILE_TYPES.iter().any(|k| &k[..] == t))) {
            Some((name, e)) => {
                out.push(name);
                i = e + 4;
            }
            None => i += 1,
        }
    }
    out
}

/// The audio clips, in the order placements index them. A clip that can't be read keeps its place
/// (empty). Bytes without a clip list (made-up sessions in tests) give every definition.
pub fn clips(d: &Blocks) -> Vec<PtxClip> {
    let defs: Vec<usize> = match d.of(CLIP_LIST).first() {
        Some(&list) => d
            .children(list)
            .filter(|c| c.kind == CLIP_ENTRY)
            .filter_map(|c| d.children(c.start).find(|x| x.kind == CLIP_DEF).map(|x| x.start))
            .collect(),
        None => d.of(CLIP_DEF).to_vec(),
    };
    defs.into_iter().map(|i| clip(d, i).unwrap_or(PtxClip { name: String::new(), offset: 0, length: 0, file: None })).collect()
}

/// A clip definition (versions 1 to 5): name, five bytes of which the high nibbles of the second
/// and third are the widths of the offset and length, then those. The file index follows the
/// block, in the entry around it.
fn clip(d: &Blocks, block: usize) -> Option<PtxClip> {
    let b = d.upto(block);
    let (name, end) = b.name(block + 9)?;
    let h = b.get(end, 5)?;
    let (w_offset, w_length) = (usize::from(h[1] >> 4).min(8), usize::from(h[2] >> 4).min(8));
    let offset = b.uint(end + 5, w_offset)?;
    let length = b.uint(end + 5 + w_offset, w_length)?;
    let file = d.at(block).and_then(|x| d.bytes().usize(x.end, 4));
    Some(PtxClip { name, offset, length, file })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0x5a, 1, 0];
        v.extend_from_slice(&u32::try_from(payload.len() + 2).unwrap().to_le_bytes());
        v.extend_from_slice(&kind.to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn named(name: &str) -> Vec<u8> {
        let mut v = u32::try_from(name.len()).unwrap().to_le_bytes().to_vec();
        v.extend_from_slice(name.as_bytes());
        v
    }

    fn record(kind: u8, name: &str, tail: &[u8; 4]) -> Vec<u8> {
        let mut v = vec![kind, 0, 0, 0, 0];
        v.extend(named(name));
        v.extend_from_slice(tail);
        v
    }

    /// A file written without a type still takes its index.
    #[test]
    fn every_file_record_counts_typed_or_not() {
        let records = [record(1, "Audio Files", &[0; 4]), record(2, "a.wav", &[0; 4]), record(2, "b.wav", b"EVAW"), record(0, "Disk", &[1; 4])];
        let mut table = 4u32.to_le_bytes().to_vec();
        table.extend(records.concat());
        let mut list = 2u32.to_le_bytes().to_vec();
        list.extend(block(FILE_NAMES, &table));
        assert_eq!(files(&Blocks::new(&block(FILE_LIST, &list))), ["a.wav", "b.wav"]);
    }

    /// A clip group's definition sits in its own list, before the audio clips: placements don't
    /// count it.
    #[test]
    fn placements_index_the_audio_clip_list_only() {
        let def = |name: &str| {
            let mut p = named(name);
            p.extend_from_slice(&[0, 0x10, 0x10, 0, 0, 0, 9]);
            block(CLIP_DEF, &p)
        };
        let group = block(0x262c, &block(0x262b, &def("Audio 1.grp")));
        let list = block(CLIP_LIST, &[block(CLIP_ENTRY, &def("first")), block(CLIP_ENTRY, &def("second"))].concat());
        let b = [group, list].concat();
        assert_eq!(clips(&Blocks::new(&b)).iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["first", "second"]);
    }
}
