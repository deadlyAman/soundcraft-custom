//! What sits on the playlists.

use crate::ptx::{PtxFade, PtxPlacement};
use crate::ptx_blocks::Blocks;

/// A playlist: its name, then its placements.
pub(crate) const PLAYLIST: u16 = 0x1052;
/// A placement (versions 8 and 10): u16 whose low byte's bit 0 mutes the clip, u32 index, u8,
/// u64 sample position, u8 flags. The byte after the block, in the block around it, is 1 when the
/// index counts the fade list instead of the clip list.
///
/// The mute bit is confirmed against bounces in both versions (1 of 46 version 8 and 2 of 98
/// version 10 clips with it are heard, against about half of the others). Flags 3 is the usual
/// value; bit 1 clear is read as muted too, but that is not settled: most such clips have their
/// tail under the next one, and a few are heard in bounces.
pub(crate) const PLACEMENT: u16 = 0x104f;

/// What the playlists hold, in file order.
#[derive(Debug, Default)]
pub struct Placed {
    pub clips: Vec<PtxPlacement>,
    pub fades: Vec<PtxFade>,
}

/// Every placement, on the playlist whose block is innermost around it. `clips` is the length of
/// the clip list.
pub fn placed(d: &Blocks, clips: usize) -> Placed {
    let mut out = Placed::default();
    for &p in d.of(PLACEMENT) {
        let Some(block) = d.at(p) else { continue };
        let b = d.upto(p);
        let (Some(index), Some(position)) = (b.usize(p + 11, 4), b.uint(p + 16, 8)) else { continue };
        let name = d.ancestors(p).filter(|x| x.kind == PLAYLIST).find_map(|x| d.upto(x.start).name(x.start + 9));
        let Some((playlist, _)) = name else { continue };
        if block.version >= 8 && d.bytes().byte(block.end) == Some(1) {
            out.fades.push(PtxFade { playlist, fade: index, position });
        } else if index < clips {
            let muted = b.byte(p + 24).is_some_and(|f| f & 0x02 == 0) || block.version >= 8 && b.byte(p + 9).is_some_and(|v| v & 1 != 0);
            out.clips.push(PtxPlacement { playlist, clip: index, position, muted });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A placement block of `version`, with its first payload byte, flags and the byte after it.
    fn placement(version: u8, first: u8, flags: u8, after: u8) -> Vec<u8> {
        let mut p = vec![first, 0];
        p.extend_from_slice(&0u32.to_le_bytes());
        p.push(0);
        p.extend_from_slice(&1000u64.to_le_bytes());
        p.push(flags);
        // Version 10 appends three bytes to version 8's.
        p.resize(if version >= 10 { 35 } else { 32 }, 0);
        let mut v = vec![0x5a, version, 0];
        v.extend_from_slice(&u32::try_from(p.len() + 2).unwrap().to_le_bytes());
        v.extend_from_slice(&PLACEMENT.to_le_bytes());
        v.extend(p);
        v.push(after);
        v
    }

    #[test]
    fn mute_bits_mute_and_fades_stand_apart() {
        let all = [(8, 1, 2, 0), (10, 1, 2, 0), (8, 0, 0, 0), (8, 0, 2, 1), (10, 0, 2, 0), (10, 0, 0, 1)];
        let mut name = 3u32.to_le_bytes().to_vec();
        name.extend_from_slice(b"Vox");
        name.extend(all.iter().flat_map(|&(v, a, f, z)| placement(v, a, f, z)));
        let mut b = vec![0x5a, 3, 0];
        b.extend_from_slice(&u32::try_from(name.len() + 2).unwrap().to_le_bytes());
        b.extend_from_slice(&PLAYLIST.to_le_bytes());
        b.extend(name);
        let got = placed(&Blocks::new(&b), 1);
        assert_eq!(got.clips.iter().map(|c| c.muted).collect::<Vec<_>>(), [true, true, true, false]);
        assert_eq!(got.fades.len(), 2);
    }
}
