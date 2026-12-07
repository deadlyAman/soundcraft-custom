//! Which mixer track belongs to which listed track. The list of the session's tracks and the
//! mixer's track blocks are separate: a basic folder is listed and has no mixer track, so the two
//! can't be paired by position. Both name a track's ids.

use crate::ptx_blocks::Blocks;

/// A mixer track: its name block, inserts and mixer paths.
const TRACK: u16 = 0x261b;
/// Its name block ([`TRACK_NAME`] inside this): name, flags, u32 0x2a, an 8-byte id, a 16-byte id.
const TRACK_HEAD: u16 = 0x102d;
const TRACK_NAME: u16 = 0x2619;
/// Only mixer tracks have an insert container.
const TRACK_INSERTS: u16 = 0x2627;
/// Marks the 8-byte id.
const ID_MARK: [u8; 4] = [0x2a, 0, 0, 0];

/// The mixer tracks' block starts, in file order.
pub fn mixer_tracks(d: &Blocks) -> Vec<usize> {
    d.of(TRACK).iter().copied().filter(|&t| d.children(t).any(|c| c.kind == TRACK_INSERTS)).collect()
}

/// A track's marked 8-byte id (with its mark) and the 16-byte id after it.
fn ids<'a>(d: &Blocks<'a>, track: usize) -> Option<(&'a [u8], &'a [u8])> {
    let head = d.children(track).find(|c| c.kind == TRACK_HEAD)?;
    let name = d.children(head.start).find(|c| c.kind == TRACK_NAME)?;
    let b = d.upto(name.start);
    let (_, end) = b.name(name.start + 9)?;
    let rest = b.b.get(end..)?;
    let at = rest.windows(4).position(|w| w == ID_MARK)?;
    Some((rest.get(at..at + 12)?, rest.get(at + 12..at + 28)?))
}

/// For each listed track (its entry's bytes after the name), the mixer track block that is it.
/// An entry names a track's 8-byte id, or in some sessions only its 16-byte one. When the ids
/// don't place every mixer track on exactly one entry, they pair in order, as far as both go.
pub fn pair(d: &Blocks, entries: &[&[u8]]) -> Vec<Option<usize>> {
    let tracks = mixer_tracks(d);
    let mut out = vec![None; entries.len()];
    let holds = |entry: &[u8], id: &[u8]| id.iter().any(|&x| x != 0) && entry.windows(id.len()).any(|w| w == id);
    let by_id = tracks.iter().all(|&t| {
        let Some((short, long)) = ids(d, t) else { return false };
        let found = |id: &[u8]| entries.iter().position(|e| holds(e, id));
        match found(short).or_else(|| found(long)).and_then(|i| out.get_mut(i)) {
            Some(slot @ None) => {
                *slot = Some(t);
                true
            }
            _ => false,
        }
    });
    if !by_id {
        out = (0..entries.len()).map(|i| tracks.get(i).copied()).collect();
    }
    out
}
