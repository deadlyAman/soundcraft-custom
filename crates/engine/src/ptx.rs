//! Pro Tools session (`.ptx`) import, as observed in sessions saved by Pro Tools 10: the audio
//! tracks and where their clips sit, their inserts, and their routing (output, sends, and the bus
//! an aux listens to), and the session tempo. No automation yet.
//!
//! The file past its first 4096 bytes is XORed block by block (4096-byte blocks, key = block
//! index times a per-file step). Its contents are nested blocks: `0x5a`, u16 version, u32 length,
//! u16 type, payload ([`crate::ptx_blocks`] checks the header and walks them once). Clip definitions (type 0x2628, in index order) hold a name and a stretch of one
//! audio file; placements (type 0x104f) put a clip index at a sample position, under the name
//! block (type 0x1052) of their playlist.
//!
//! Routing is laid out the same in Pro Tools 10 and 2018+ sessions. The bus list (0x2603) holds
//! one 0x2602 per path: internal busses and output busses (those mapped to hardware outputs).
//! Each track (0x261b, in track order) holds one 0x260d per mixer path, the first being its
//! output and the rest its sends, each naming its destination path; after its blocks comes the
//! name of its input.
//!
//! The tempo ruler is laid out the same in every family (see [`TEMPO`]); where the conductor
//! switch and the manual tempo sit differs (see [`Profile::tempo_source`]).

use crate::io::{add_source, file_found, read_file};
use crate::ptx_blocks::{Blocks, Bytes};
use crate::ptx_session::media::{CLIP_DEF, CLIP_ENTRY, CLIP_LIST};
use crate::ptx_session::playlists::{PLACEMENT, PLAYLIST};
use crate::ptx_session::{media, playlists, tracks};
use crate::{Engine, EngineError, Result};
use soundcraft_model::{BusId, ChannelFormat, Clip, Route, SendSlot, Session, SourceId, TrackId, TrackKind};
use soundcraft_time::{SampleRate, Samples};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const PLAIN: usize = 4096;
/// One per track, in track order: the name of the playlist the track plays.
const ACTIVE: u16 = 0x210b;
/// In the session header, one per track in track order (the list comes twice): u16 track type
/// (as in [`ACTIVE`]), then the name of the playlist it plays, then the track's id.
const HEADER_TRACK: u16 = 0x251a;
/// The track list (rulers first), in track order.
const TRACKS: u16 = 0x2619;
/// Track-list entries that are rulers, not tracks.
const RULERS: [&str; 5] = ["Tempo", "Meter", "Key Signature", "Chord Symbols", "Markers"];
/// The plugins the session uses (named ones, in index order).
const PLUGIN: u16 = 0x1017;
/// One per track, in track order: its inserts.
const TRACK_INSERTS: u16 = 0x2627;
/// An insert: plugin index ([`INSERT_PLUGIN`] child) and settings ([`INSERT_PLACE`] child).
const INSERT: u16 = 0x2615;
const INSERT_PLUGIN: u16 = 0x2626;
const INSERT_PLACE: u16 = 0x2613;
/// A plugin's settings chunk inside an insert: u32 version, u32 length, then the bytes.
const CHUNK: u16 = 0x1038;
/// An insert slot: the [`INSERT`], then its [`PLUGIN_AUTOMATION`].
const INSERT_SLOT: u16 = 0x2616;
/// An insert's automation: one [`AUTOMATION_LANE`] per automated parameter.
const PLUGIN_AUTOMATION: u16 = 0x2614;
/// One parameter's automation: its [`BREAKPOINTS`], then the parameter's name.
const AUTOMATION_LANE: u16 = 0x260f;
/// Breakpoints: payload u32 count @+10, u16 value width @+14 (4 for plugins), then from +22
/// per point a u32 sample position and an i32 value (-2^30..2^30 = 0..1 of the control).
const BREAKPOINTS: u16 = 0x260b;
/// The length of the header Pro Tools puts before a plugin's own settings data.
const AAX_HEADER: usize = 56;
/// The session's bus list: one [`PATH`] per bus or output bus (and per mono half of a stereo one).
const BUS_LIST: u16 = 0x2603;
/// A path: u8, u8 (1 for a whole path, 0 for one of its channels), name, u32 channel count, a u16
/// per channel; a whole path then has `ff ff 01` and a byte that is 1 when it feeds hardware.
const PATH: u16 = 0x2602;
/// A mixer path's automation lane: level, then (in sessions seen) mute and the two panners.
const MIXER_LANE: u16 = 0x260a;
/// A track: its name, inserts, mixer paths, then its input.
const TRACK: u16 = 0x261b;
/// One of a track's mixer paths: the first is its output, the others its sends.
const MIXER_PATH: u16 = 0x260d;
/// A mixer path's level: u8, then i32 tenths of a dB (-1440 is -inf).
const LEVEL: u16 = 0x1029;
/// A mixer path's destination: u16 id, two flags, the path's id (36 bytes in all), then its name.
const DESTINATION: u16 = 0x260e;
/// The tempo ruler's events: "Tempo" (no length before it), u16, u32 length, u32 event count,
/// u32, then per event "Const", u16, u32 length (46), then "TMS", u16, u32 20, u8, u8 (1 when a
/// sample position follows), u64 sample position, u64 tick ([`PT_TICK_ZERO`] is bar 1), u8, u8,
/// f64 BPM, u32 ticks per beat ([`PT_TICKS_PER_QUARTER`] for quarter notes). The block ends with
/// the session's sample rate (f64). Written twice in Pro Tools 12 and later; the first copy sits
/// in the Tempo ruler track ([`TEMPO_RULER`]).
const TEMPO: u16 = 0x2028;
/// The Tempo ruler track (Pro Tools 12 and later): after its [`TEMPO`] block come the manual
/// tempo (f64) and the conductor switch (u8, 1 when the ruler plays, 0 when the manual tempo does).
const TEMPO_RULER: u16 = 0x2718;
/// The meter ruler's events: "Meter", u16, u32 length, u32 count, then per event u64 tick, u32,
/// u32 numerator, u32 denominator (rest unknown). No events means 4/4.
const METER: u16 = 0x2029;
/// Transport settings: byte 44 of the payload is the conductor switch (as in [`TEMPO_RULER`]),
/// followed at byte 54 by u32 [`PT_TICKS_PER_QUARTER`]. The only place Pro Tools 10 writes it.
const TRANSPORT: u16 = 0x2023;
/// Click and count-off settings; the manual tempo is the f64 at byte 21 of the payload (with
/// u16 BPM x 100 just before it). The only place Pro Tools 10 writes it.
const CLICK: u16 = 0x2055;
/// A track's display settings, one per track (Pro Tools 2018 on): u16 track index (in track
/// order) at byte 9, u16 colour at byte 13, an index into Pro Tools' colour palette;
/// [`DEFAULT_COLOR`] is a track never coloured.
const TRACK_DISPLAY: u16 = 0x2589;
/// The palette index of a track Pro Tools never coloured (1492 of 1700 tracks in 18 sessions).
const DEFAULT_COLOR: u16 = 97;
/// Pro Tools ticks per quarter note.
const PT_TICKS_PER_QUARTER: u64 = 960_000;
/// The Pro Tools tick of bar 1.
const PT_TICK_ZERO: u64 = 1_000_000_000_000;

/// A plugin on a track's insert.
#[derive(Debug, Clone, PartialEq)]
pub struct PtxInsert {
    pub playlist: String,
    /// Insert slot 0-9 (`None` when the session doesn't give one).
    pub slot: Option<usize>,
    pub plugin: String,
    /// The plugin's saved settings as Pro Tools stored them (its chunk), when there is one.
    pub state: Option<Vec<u8>>,
    /// The insert is switched off: the byte after its settings chunk is 0 (1 when on).
    pub bypassed: bool,
    /// The plugin takes mono in and gives stereo out (a mono/stereo plugin on a mono track).
    pub stereo_out: bool,
    /// The insert's automated parameters.
    pub automation: Vec<PtxLane>,
}

/// One automated plugin parameter: its name and breakpoints (sample position, 0..1 of the
/// control's travel).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PtxLane {
    pub name: String,
    pub points: Vec<(u64, f32)>,
}

/// A plugin the imported session uses that isn't installed here, and the slots it was on.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MissingPlugin {
    pub name: String,
    pub targets: Vec<(TrackId, Option<usize>)>,
    /// Automation per target (positions already on the imported timeline), applied to whatever
    /// plugin the user puts there, matched by parameter name.
    pub lanes: Vec<(TrackId, Option<usize>, Vec<PtxLane>)>,
}

/// Reads each track's playlist and type (2 aux, 5 master, else audio) from one place in the
/// session, in track order. Takes the decoded session and how many tracks it has.
type TrackList = for<'a> fn(&Blocks<'a>, usize) -> Vec<Listed<'a>>;
/// A listed track: the playlist it plays, its type, and its entry's bytes after the name (they
/// hold the track's ids).
type Listed<'a> = (String, u8, &'a [u8]);
/// Reads each track's routing, in track order.
type RouteList = fn(&Blocks, &[Option<usize>]) -> Vec<PtxRoute>;
/// Reads the plugins on tracks' inserts, given the playlist each track plays.
type InsertList = fn(&Blocks, &[String], &[Option<usize>]) -> Vec<PtxInsert>;
/// Reads the session's tempo: the ruler, the manual tempo and which of them plays.
type TempoRead = fn(&Blocks) -> PtxTempo;

/// How a session is read, by the Pro Tools version family that saved it. A family is one entry
/// here; what it reads differently is in the methods below (one per source of track order and
/// type, routes and plugins), not in branches through the parser.
///
/// Pro Tools 10.x and 12.x sessions in the sample library (10.3.9, 10.3.10, 12.5.0, 12.5.2,
/// 12.6.0) have the same layout: the header track list (`0x251a`, written twice), the track list
/// (`0x2619`), no playlist list (`0x210b`), the same bus list, mixer paths and insert chunks, so
/// [`Profile::Pt10`] and [`Profile::Pt12`] read them the same way. They are kept apart so a
/// difference found later lands in one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    /// Pro Tools 10.x (version in the header).
    Pt10,
    /// Pro Tools 12.x (version in the header).
    Pt12,
    /// No (or an unrecognised) version, but the classic layout: a track list and no playlist list.
    ClassicUnknown,
    /// Pro Tools 2018 and later (no version written, inferred from the playlist list): the
    /// playlist each track plays, with its type.
    Modern,
    /// Neither layout: one take per family is loaded.
    #[default]
    Unknown,
}

impl Profile {
    pub fn label(self) -> &'static str {
        match self {
            Profile::Pt10 => "pt10",
            Profile::Pt12 => "pt12",
            Profile::ClassicUnknown => "classic-unknown",
            Profile::Modern => "modern",
            Profile::Unknown => "unknown",
        }
    }

    /// The profile for the header's version, falling back to what the session holds (a playlist
    /// list, a track list) when the version is missing or doesn't fit the layout.
    pub fn detect(version: Option<&str>, has_list: bool, has_tracks: bool) -> Profile {
        let major = version.and_then(|v| v.split('.').next()?.parse::<u32>().ok());
        match major {
            Some(m) if m >= 2018 && has_list => Profile::Modern,
            Some(10) if has_tracks => Profile::Pt10,
            // No 11.x sessions to check against: read like 12.x, the nearest known layout.
            Some(11 | 12) if has_tracks => Profile::Pt12,
            _ if has_list => Profile::Modern,
            _ if has_tracks => Profile::ClassicUnknown,
            _ => Profile::Unknown,
        }
    }

    /// Where the track order and types come from, tried in turn until one is enough (see
    /// [`Profile::needs_every_track`]); the last one tried is used.
    fn track_sources(self) -> &'static [TrackList] {
        match self {
            Profile::Pt10 | Profile::Pt12 | Profile::ClassicUnknown => &[header_tracks, named_tracks],
            Profile::Modern => &[playlist_list, header_tracks, named_tracks],
            Profile::Unknown => &[],
        }
    }

    /// A source that lists fewer tracks than the session has is passed over (classic layouts,
    /// where the header list can be short); else any non-empty source is used.
    fn needs_every_track(self) -> bool {
        matches!(self, Profile::Pt10 | Profile::Pt12 | Profile::ClassicUnknown)
    }

    /// Where the routing comes from: the same track blocks in every family seen so far.
    fn route_source(self) -> RouteList {
        match self {
            Profile::Pt10 | Profile::Pt12 | Profile::ClassicUnknown | Profile::Modern | Profile::Unknown => track_routes,
        }
    }

    /// Where the inserts come from: the same plugin list and insert chunks in every family.
    fn insert_source(self) -> InsertList {
        match self {
            Profile::Pt10 | Profile::Pt12 | Profile::ClassicUnknown | Profile::Modern | Profile::Unknown => chunk_inserts,
        }
    }

    /// Where the tempo comes from. The ruler ([`TEMPO`]) is the same in every family. Pro Tools
    /// 12 and later (and the classic sessions with no version) write the manual tempo and the
    /// conductor switch after the ruler ([`TEMPO_RULER`]); Pro Tools 10 has no ruler track and
    /// keeps them in the transport ([`TRANSPORT`]) and click ([`CLICK`]) settings, which the others
    /// also write, so those are the fallback in every family.
    pub fn tempo_source(self) -> TempoRead {
        match self {
            Profile::Pt10 | Profile::Pt12 | Profile::ClassicUnknown | Profile::Modern | Profile::Unknown => session_tempo,
        }
    }

    /// The playlists the session names may not be all that play (tracks renamed since, or no
    /// list at all): families of takes none of them covers add their best take. Modern sessions
    /// list exactly what plays.
    pub fn adds_best_takes(self) -> bool {
        !matches!(self, Profile::Modern)
    }
}

/// The version Pro Tools wrote in the plain header (`10.3.9`, `12.5.2`, `2019.6.0`), if any.
pub fn pt_version(b: &[u8]) -> Option<String> {
    let head = b.get(..b.len().min(PLAIN))?;
    let at = head.windows(9).position(|w| w == b"Pro Tools")?;
    let tail = head.get(at..head.len().min(at + 96))?;
    let text: String = tail.iter().map(|&c| if c.is_ascii_graphic() { char::from(c) } else { ' ' }).collect();
    text.split_whitespace()
        .find(|w| {
            let parts: Vec<&str> = w.split('.').collect();
            parts.len() >= 2 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
        })
        .map(str::to_string)
}

/// The listed track in the block at `i` whose playlist name starts at `name`.
fn listed<'a>(d: &Blocks<'a>, i: usize, name: usize, kind: u8) -> Option<Listed<'a>> {
    let b = d.upto(i);
    let (playlist, end) = b.name(name)?;
    Some((playlist, kind, b.b.get(end..)?))
}

/// Modern: the playlist list, one per track (the byte before the name is the track type).
fn playlist_list<'a>(d: &Blocks<'a>, _count: usize) -> Vec<Listed<'a>> {
    d.of(ACTIVE).iter().filter_map(|&i| listed(d, i, i + 13, d.upto(i).byte(i + 12)?)).collect()
}

/// The session header lists each track's playlist and type, in track order (twice). Tracks are
/// often not named after the playlist they play (duplicated, renamed, or playing another take).
fn header_tracks<'a>(d: &Blocks<'a>, count: usize) -> Vec<Listed<'a>> {
    d.of(HEADER_TRACK).iter().take(count).filter_map(|&i| listed(d, i, i + 11, d.upto(i).byte(i + 9)?)).collect()
}

/// The track list carries the names, and a Pro Tools track is usually named after the playlist
/// it plays. The rulers come first; one insert container follows per track. No types.
fn named_tracks<'a>(d: &Blocks<'a>, count: usize) -> Vec<Listed<'a>> {
    d.of(TRACKS).iter().filter_map(|&i| listed(d, i, i + 9, 0)).filter(|(n, ..)| !RULERS.contains(&n.as_str())).take(count).collect()
}

/// The session's tempo as Pro Tools keeps it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PtxTempo {
    /// The tempo ruler: (ticks from bar 1, 960 per quarter note as in
    /// [`soundcraft_time::TempoMap`], quarter-note BPM), in order.
    pub ruler: Vec<(i64, f64)>,
    /// The tempo that plays when the conductor (the ruler) is off.
    pub manual: Option<f64>,
    /// The conductor switch: on, the ruler plays; off, the manual tempo does.
    pub conductor: Option<bool>,
    /// Where bar 1 sits on the timeline (samples), as the ruler's first event gives it.
    pub song_start: Option<u64>,
    /// The meter at bar 1 (numerator, denominator), when the session writes one.
    pub meter: Option<(u32, u32)>,
}

impl PtxTempo {
    /// The tempo changes that play, as (tick, BPM): the manual tempo when the conductor is off,
    /// else the ruler. Empty when the session holds neither.
    pub fn plays(&self) -> Vec<(i64, f64)> {
        match (self.conductor, self.manual) {
            (Some(false), Some(bpm)) => vec![(0, bpm)],
            (Some(false), None) => Vec::new(),
            _ => self.ruler.clone(),
        }
    }

    /// The tempo at bar 1, if the session holds one.
    pub fn bpm(&self) -> Option<f64> {
        self.plays().first().map(|&(_, bpm)| bpm)
    }
}

fn float(b: Bytes, at: usize) -> Option<f64> {
    Some(f64::from_bits(b.uint(at, 8)?)).filter(|v| v.is_finite())
}

fn bpm_ok(bpm: f64) -> Option<f64> {
    (5.0..=1000.0).contains(&bpm).then_some(bpm)
}

/// The conductor switch byte: 1 on, 0 off, anything else unknown.
fn switch(byte: Option<u8>) -> Option<bool> {
    match byte {
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    }
}

/// The tempo ruler's events from the first [`TEMPO`] block; the manual tempo and conductor switch
/// after it, else from the transport and click settings; the meter at bar 1.
fn session_tempo(d: &Blocks) -> PtxTempo {
    let mut t = PtxTempo::default();
    let named = |i: usize, name: &[u8]| d.upto(i).get(i + 9, 5) == Some(name);
    let Some(ruler) = d.of(TEMPO).iter().copied().find(|&i| named(i, b"Tempo")).and_then(|i| d.at(i)) else { return t };
    let (at, end) = (ruler.start, ruler.end);
    let b = d.upto(at);
    let count = b.uint(at + 20, 4).unwrap_or(0);
    let per_tick = PT_TICKS_PER_QUARTER / soundcraft_time::TICKS_PER_QUARTER.unsigned_abs();
    let mut pos = at + 28;
    for _ in 0..count {
        if pos >= end || b.get(pos, 5) != Some(&b"Const"[..]) {
            break;
        }
        let q = pos + 5;
        let Some(len) = b.usize(q + 2, 4) else { break };
        if b.get(q + 6, 3) != Some(&b"TMS"[..]) {
            break;
        }
        let tick = b.uint(q + 25, 8).and_then(|v| v.checked_sub(PT_TICK_ZERO));
        let beat = b.uint(q + 43, 4).filter(|&v| v > 0);
        if let (Some(tick), Some(raw), Some(beat)) = (tick, float(b, q + 35), beat) {
            // A tempo counted in other note values (eighths, dotted quarters) becomes quarter notes.
            if let Some(bpm) = bpm_ok(raw * beat as f64 / PT_TICKS_PER_QUARTER as f64) {
                if t.ruler.is_empty() && b.byte(q + 16) == Some(1) {
                    t.song_start = b.uint(q + 17, 8);
                }
                t.ruler.push((i64::try_from(tick / per_tick).unwrap_or(i64::MAX), bpm));
            }
        }
        pos = (q + 6).saturating_add(len);
    }
    // Pro Tools 12 and later: the manual tempo and the switch follow the ruler inside its track.
    if let Some(track) = d.ancestors(at).find(|x| x.kind == TEMPO_RULER && x.end >= end + 9) {
        let b = d.upto(track.start);
        t.manual = float(b, end).and_then(bpm_ok);
        t.conductor = switch(b.byte(end + 8));
    }
    if t.conductor.is_none() {
        t.conductor = d
            .of(TRANSPORT)
            .iter()
            .find(|&&i| d.upto(i).uint(i + 9 + 54, 4) == Some(PT_TICKS_PER_QUARTER))
            .and_then(|&i| switch(d.upto(i).byte(i + 9 + 44)));
    }
    if t.manual.is_none() {
        t.manual = d.of(CLICK).iter().find_map(|&i| float(d.upto(i), i + 30).and_then(bpm_ok));
    }
    t.meter = d.of(METER).iter().copied().find(|&i| named(i, b"Meter")).and_then(|i| {
        let b = d.upto(i);
        if b.uint(i + 20, 4)? == 0 || b.uint(i + 24, 8)? != PT_TICK_ZERO {
            return None;
        }
        Some((u32::try_from(b.uint(i + 36, 4)?).ok()?, u32::try_from(b.uint(i + 40, 4)?).ok()?))
    });
    t
}

/// The BPM as the import message shows it (three decimals at most).
fn show_bpm(bpm: f64) -> String {
    format!("{}", (bpm * 1000.0).round() / 1000.0)
}

/// A clip as the session defines it: a stretch of one audio file.
#[derive(Debug, Clone, PartialEq)]
pub struct PtxClip {
    pub name: String,
    /// Where the clip starts in its file (samples).
    pub offset: u64,
    pub length: u64,
    /// The clip's audio file, as an index into [`Ptx::files`] (the u32 after its definition).
    pub file: Option<usize>,
}

/// A clip placed on a playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct PtxPlacement {
    pub playlist: String,
    /// Index into [`Ptx::clips`].
    pub clip: usize,
    /// Timeline position (samples).
    pub position: u64,
    /// The clip is muted (Pro Tools greys it out and it doesn't play).
    pub muted: bool,
}

/// A fade placed on a playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct PtxFade {
    pub playlist: String,
    /// Index into the session's fade list.
    pub fade: usize,
    /// Timeline position (samples).
    pub position: u64,
}

/// A path in the session's bus list.
#[derive(Debug, Clone, PartialEq)]
pub struct PtxPath {
    pub name: String,
    pub channels: usize,
    /// An output bus, mapped to hardware outputs; else an internal bus.
    pub hardware: bool,
}

/// Where a listed track's signal comes from and goes, by path name.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PtxRoute {
    pub input: Option<String>,
    pub output: Option<String>,
    /// The level (dB) of the output path: the track's fader.
    pub fader_db: Option<f32>,
    /// The output path's two panners (left, right), -100 to 100: a mono track uses the first
    /// (the second is 0), a stereo track's are -100 and 100 until moved.
    pub pan: Option<(i32, i32)>,
    /// Each send's destination and level (dB), in send order.
    pub sends: Vec<(String, f32)>,
    /// The fader's automation (sample position, dB), when it moves.
    pub fader_auto: Vec<(u64, f32)>,
    /// Each send's level automation, in send order (empty when it doesn't move).
    pub send_auto: Vec<Vec<(u64, f32)>>,
}

#[derive(Debug, Default)]
pub struct Ptx {
    /// The audio clip list, in the order placements index it.
    pub clips: Vec<PtxClip>,
    /// The session's audio file names (`Take.01_464.wav`), in the order clips index them.
    pub files: Vec<String>,
    pub placements: Vec<PtxPlacement>,
    /// Fades on the playlists (not imported yet).
    pub fades: Vec<PtxFade>,
    /// The playlist each track plays, in track order; the others are alternate takes.
    pub active: Vec<String>,
    /// Each listed track's type, beside `active`: 2 aux, 5 master, else audio.
    pub kinds: Vec<u8>,
    /// Plugins on tracks' inserts (only when `active` is known, which ties them to tracks).
    pub inserts: Vec<PtxInsert>,
    /// The session's busses and output busses.
    pub paths: Vec<PtxPath>,
    /// Each track's routing, beside `active`.
    pub routes: Vec<PtxRoute>,
    /// The Pro Tools version in the header, when written.
    pub version: Option<String>,
    /// How this session was read.
    pub profile: Profile,
    /// The session's tempo.
    pub tempo: PtxTempo,
    /// Each track's palette colour (by track order, as `active`), `None` when never coloured.
    pub colors: Vec<Option<u16>>,
    /// The block versions in the file, by content type.
    pub versions: BTreeMap<u16, BTreeSet<u16>>,
    /// What may make the import wrong or incomplete: a damaged file, blocks the importer reads in
    /// a version no sample session has.
    pub warnings: Vec<String>,
}

/// The content types the importer reads, what each holds, and the block versions seen in the
/// sample sessions.
const SEEN_VERSIONS: &[(u16, &str, &[u16])] = &[
    (CLIP_DEF, "clip definitions", &[1, 2, 3, 4, 5]),
    (media::FILE_LIST, "audio file list", &[2, 3]),
    (media::FILE_NAMES, "audio file names", &[1]),
    (CLIP_LIST, "audio clip list", &[1]),
    (CLIP_ENTRY, "audio clip entries", &[2, 3, 4, 5, 6, 7, 8, 9, 10, 11]),
    (PLAYLIST, "playlists", &[2, 3]),
    (PLACEMENT, "clip placements", &[8, 10]),
    (ACTIVE, "playlist list", &[1]),
    (HEADER_TRACK, "header track list", &[2, 4, 5, 6, 7, 8, 9, 10]),
    (TRACKS, "track list", &[1, 7, 8, 9]),
    (PLUGIN, "plugin list", &[4, 5, 6, 7, 9]),
    (TRACK_INSERTS, "track inserts", &[1]),
    (INSERT, "inserts", &[1]),
    (INSERT_SLOT, "insert slots", &[1]),
    (INSERT_PLUGIN, "insert plugin index", &[1]),
    (INSERT_PLACE, "insert slot number", &[3, 5, 6, 7, 8, 10]),
    (CHUNK, "plugin settings", &[1, 2]),
    (PLUGIN_AUTOMATION, "plugin automation", &[1]),
    (AUTOMATION_LANE, "automation lanes", &[1, 2]),
    (BREAKPOINTS, "automation breakpoints", &[1]),
    (BUS_LIST, "bus list", &[1, 2]),
    (PATH, "busses", &[3, 5, 6, 7, 8, 10, 11, 12, 14]),
    (TRACK, "track routing", &[1, 6, 7, 8, 9, 10, 11, 12, 13, 14]),
    (MIXER_PATH, "mixer paths", &[1, 3, 5]),
    (DESTINATION, "mixer destinations", &[1, 2, 3, 4, 5, 7, 8, 9]),
    (LEVEL, "mixer levels", &[7, 8, 9, 13]),
    (MIXER_LANE, "mixer automation", &[1]),
    (TEMPO, "tempo ruler", &[3]),
    (TEMPO_RULER, "tempo track", &[2]),
    (METER, "meter ruler", &[1]),
    (TRANSPORT, "transport settings", &[18, 21, 23]),
    (CLICK, "click settings", &[5]),
    (TRACK_DISPLAY, "track colours", &[2, 4, 5, 6, 7, 9, 10]),
];

/// A warning per content type the importer reads that comes in a version not in [`SEEN_VERSIONS`].
fn version_warnings(versions: &BTreeMap<u16, BTreeSet<u16>>) -> Vec<String> {
    SEEN_VERSIONS
        .iter()
        .filter_map(|(kind, what, seen)| {
            let new: Vec<String> = versions.get(kind)?.iter().filter(|v| !seen.contains(v)).map(u16::to_string).collect();
            (!new.is_empty()).then(|| format!("{what} (block {kind:#06x}) in version {}, not seen before: check them", new.join(", ")))
        })
        .collect()
}

/// Undoes the session's XOR. Block 1's padding is mostly zeros, so its most common byte is the step.
pub fn decode(raw: &[u8]) -> Vec<u8> {
    let mut counts = [0usize; 256];
    for &x in raw.iter().skip(PLAIN).take(PLAIN) {
        counts[usize::from(x)] += 1;
    }
    let step = (0u8..=255).max_by_key(|&k| counts[usize::from(k)]).unwrap_or(0);
    raw.iter().enumerate().map(|(i, &x)| if i < PLAIN { x } else { x ^ ((i >> 12) as u8).wrapping_mul(step) }).collect()
}

/// The 8-byte ids (each after a u32 0x2a) in `b[from..to]`.
fn path_ids(b: &[u8], from: usize, to: usize) -> Vec<&[u8]> {
    let Some(span) = b.get(from..to.min(b.len())) else { return Vec::new() };
    (0..span.len().saturating_sub(11)).filter(|&j| span[j..j + 4] == [0x2a, 0, 0, 0]).filter_map(|j| span.get(j + 4..j + 12)).collect()
}

/// The session's bus list. A channel of a path (`Bus 43` of `Bus 43-44`) feeds hardware when its
/// path does: it names its path's id after its own.
fn bus_paths(d: &Blocks) -> Vec<PtxPath> {
    let Some(&list) = d.of(BUS_LIST).first() else { return Vec::new() };
    let mut whole: Vec<(&[u8], bool)> = Vec::new();
    let mut parts: Vec<(PtxPath, Option<&[u8]>)> = Vec::new();
    for block in d.children(list).filter(|c| c.kind == PATH) {
        let (p, p_end) = (block.start, block.end);
        let b = d.upto(p);
        let Some((name, at)) = b.name(p + 11) else { continue };
        let Some(channels) = b.usize(at, 4).filter(|&n| (1..=64).contains(&n)) else { continue };
        let rest = at + 4 + 2 * channels;
        let ids = path_ids(b.b, rest, (rest + 48).min(p_end));
        if b.byte(p + 10) == Some(1) {
            let hardware = b.get(rest, 4).is_some_and(|f| f[..3] == [0xff, 0xff, 1] && f[3] == 1);
            if let Some(id) = ids.first() {
                whole.push((id, hardware));
            }
            parts.push((PtxPath { name, channels, hardware }, None));
        } else {
            parts.push((PtxPath { name, channels, hardware: false }, ids.get(1).copied()));
        }
    }
    parts
        .into_iter()
        .map(|(mut path, parent)| {
            if let Some(parent) = parent {
                path.hardware = whole.iter().any(|(id, hw)| *id == parent && *hw);
            }
            path
        })
        .collect()
}

/// The panners in a mixer path's level block (a u8, then i32s: level in tenths of a dB, two
/// words that are 0 in sessions seen, the first panner, six words on, the second panner). A
/// block with those two words set is a layout not understood: none.
fn mixer_pan(level: Bytes) -> Option<(i32, i32)> {
    let word = |i: usize| level.i32(1 + 4 * i);
    let (left, right) = (word(3)?, word(10)?);
    let sane = |v: i32| (-100..=100).contains(&v);
    (word(1)? == 0 && word(2)? == 0 && sane(left) && sane(right)).then_some((left, right))
}

/// A track's routing: the destination (and level) of each of its mixer paths, and the input
/// named after its blocks (`01`, a flag, u16 n, n u32s, 9 bytes, then the name).
fn track_route(d: &Blocks, track: usize, end: usize) -> PtxRoute {
    let b = d.upto(track);
    let mut paths = d.children(track).filter(|c| c.kind == MIXER_PATH).map(|m| {
        let inner = |kind: u16| d.children(m.start).find(|c| c.kind == kind);
        let dest = inner(DESTINATION).and_then(|c| d.upto(c.start).name(c.start + 9 + 36)).map(|(n, _)| n).filter(|n| !n.is_empty())?;
        let level = inner(LEVEL);
        let tenths = level.and_then(|c| d.upto(c.start).i32(c.start + 10)).unwrap_or(0);
        let pan = level.and_then(|c| {
            let b = d.upto(c.start);
            mixer_pan(Bytes { b: b.b.get(c.start + 9..)?, ..b })
        });
        // The path's first lane is its level.
        let auto = inner(MIXER_LANE).map(|c| level_lane(d, c.start)).unwrap_or_default();
        Some((dest, tenths as f32 / 10.0, pan, auto))
    });
    let (output, fader_db, pan, fader_auto) = match paths.next().flatten() {
        Some((n, db, pan, auto)) => (Some(n), Some(db), pan, auto),
        None => (None, None, None, Vec::new()),
    };
    let (sends, send_auto): (Vec<(String, f32)>, Vec<Vec<(u64, f32)>>) = paths.flatten().map(|(n, db, _, auto)| ((n, db), auto)).unzip();
    // The input follows the last mixer path; some tracks have two more bytes before it.
    let last = d.children(track).filter(|c| c.kind == MIXER_PATH).map(|c| c.end).max().unwrap_or(track + 9);
    let input = [last, last + 2].into_iter().find_map(|q| {
        if b.byte(q) != Some(1) || b.byte(q + 1).is_none_or(|f| f > 1) {
            return None;
        }
        let n = b.usize(q + 2, 2).filter(|&n| n <= 64)?;
        b.name(q + 4 + 4 * n + 9).filter(|(_, e)| *e <= end).map(|(name, _)| name)
    });
    PtxRoute { input: input.filter(|n| !n.is_empty()), output, fader_db, pan, sends, fader_auto, send_auto }
}

/// A mixer level lane (a [`MIXER_LANE`] at `at`): like [`BREAKPOINTS`] but 2-byte values, tenths
/// of a dB, so 6 bytes a point. Empty when it holds one value only (nothing moves).
fn level_lane(d: &Blocks, at: usize) -> Vec<(u64, f32)> {
    let b = d.upto(at);
    let p = at + 9;
    let (Some(count), Some(2)) = (b.usize(p + 10, 4), b.uint(p + 14, 2)) else { return Vec::new() };
    let points: Vec<(u64, f32)> = (0..count)
        .map_while(|i| {
            let o = p + 22 + i * 6;
            let v = b.i16(o + 4)?;
            Some((b.uint(o, 4)?, (f32::from(v) / 10.0).clamp(-144.0, 12.0)))
        })
        .collect();
    let moves = points.windows(2).any(|w| w[0].1 != w[1].1);
    if points.len() == count && moves { points } else { Vec::new() }
}

/// The routing of each mixer track in `owners` (the one for each listed track; a track with
/// none, such as a basic folder, has an empty route).
fn track_routes(d: &Blocks, owners: &[Option<usize>]) -> Vec<PtxRoute> {
    owners.iter().map(|t| t.and_then(|t| d.at(t)).map(|t| track_route(d, t.start, t.end)).unwrap_or_default()).collect()
}

/// Each track's palette colour, by track order ([`TRACK_DISPLAY`]); `None` for a track left on
/// the default colour, and for every track in sessions that don't write the block.
fn track_colors(d: &Blocks, count: usize) -> Vec<Option<u16>> {
    let mut out = vec![None; count];
    for &at in d.of(TRACK_DISPLAY) {
        let b = d.upto(at);
        let (Some(i), Some(c)) = (b.usize(at + 9, 2), b.uint(at + 13, 2)) else { continue };
        if let Some(slot) = out.get_mut(i)
            && c != u64::from(DEFAULT_COLOR)
        {
            *slot = u16::try_from(c).ok();
        }
    }
    out
}

/// An RGB colour for Pro Tools palette index `i`. The palette's exact colours are not known: this
/// reads it as rows of 24 hues (round the colour wheel) getting darker row by row, so tracks that
/// share a colour in Pro Tools share one here and neighbouring indices look alike.
fn palette_color(i: u16) -> [u8; 3] {
    let hue = f32::from(i % 24) * 15.0;
    let row = f32::from((i / 24).min(8));
    let (sat, val) = (0.55 + row * 0.04, 0.92 - row * 0.06);
    let c = val * sat;
    let x = c * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let (r, g, b) = match (hue / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = val - c;
    [r, g, b].map(|v| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8)
}

/// Reads the clips and their placements from a decoded session.
pub fn parse(b: &[u8]) -> Ptx {
    let d = &Blocks::new(b);
    let clips = media::clips(d);
    let playlists::Placed { clips: placements, fades } = playlists::placed(d, clips.len());
    let version = pt_version(b);
    let profile = Profile::detect(version.as_deref(), !d.of(ACTIVE).is_empty(), !d.of(TRACKS).is_empty());
    let count = d.of(TRACK_INSERTS).len();
    let mut listed: Vec<Listed> = Vec::new();
    for source in profile.track_sources() {
        listed = source(d, count);
        if !listed.is_empty() && (!profile.needs_every_track() || listed.len() >= count) {
            break;
        }
    }
    // The mixer track of each listed track; with no list, every mixer track in order.
    let owners = if listed.is_empty() {
        tracks::mixer_tracks(d).into_iter().map(Some).collect()
    } else {
        tracks::pair(d, &listed.iter().map(|(_, _, entry)| *entry).collect::<Vec<_>>())
    };
    let kinds: Vec<u8> = listed.iter().map(|(_, k, _)| *k).collect();
    let active: Vec<String> = listed.into_iter().map(|(n, ..)| n).collect();
    let inserts = (profile.insert_source())(d, &active, &owners);
    let routes = (profile.route_source())(d, &owners);
    let tempo = (profile.tempo_source())(d);
    let colors = track_colors(d, active.len());
    let versions = d.versions();
    let mut warnings: Vec<String> =
        d.broken_at.map(|at| format!("the file is truncated or damaged at byte {at}: the import may be incomplete")).into_iter().collect();
    warnings.extend(version_warnings(&versions));
    let files = media::files(d);
    Ptx { clips, files, placements, fades, active, kinds, inserts, paths: bus_paths(d), routes, version, profile, tempo, colors, versions, warnings }
}

/// The plugins on tracks' inserts: each insert's chunk names its plugin by the plugin list's ids
/// (else the insert's plugin index); the insert container it sits in is its track's.
fn chunk_inserts(d: &Blocks, active: &[String], owners: &[Option<usize>]) -> Vec<PtxInsert> {
    // Each named plugin with its ids (manufacturer, product, plugin: 4 bytes each after the name),
    // then its channels in and out (`01 00` mono, `02 01` stereo): mono in, stereo out widens.
    let plugins: Vec<(String, Vec<u8>, bool)> = d
        .of(PLUGIN)
        .iter()
        .filter_map(|&i| {
            let b = d.upto(i);
            let (n, end) = b.name(i + 10)?;
            let io = b.get(end + 12, 4);
            Some((n, b.get(end, 12)?.to_vec(), io.is_some_and(|io| io[0] == 1 && io[2] == 2)))
        })
        .filter(|(n, _, _)| !n.is_empty())
        .collect();
    d.of(INSERT)
        .iter()
        .filter_map(|&s| {
            let b = d.upto(s);
            let owner = d.ancestors(s).find(|x| x.kind == TRACK)?;
            let track = owners.iter().position(|t| *t == Some(owner.start))?;
            // The track's insert list holds one entry per slot, A to J, empty ones too: the
            // insert's place in it is its slot.
            let list = d.ancestors(s).find(|x| x.kind == TRACK_INSERTS)?;
            let slot = d.children(list.start).position(|c| c.start <= s && s < c.end).filter(|&v| v < 10);
            let end = d.at(s)?.end;
            let chunk_at = d.first_within(CHUNK, s, end);
            // After the chunk block: u8 on (1) or off (0), then `00 ff 00`.
            let bypassed = chunk_at.and_then(|k| d.at(k)).and_then(|k| d.upto(s).get(k.end, 4)).is_some_and(|f| f == [0, 0, 0xff, 0]);
            let chunk = chunk_at.and_then(|k| {
                let b = d.upto(k);
                b.get(k + 17, b.usize(k + 13, 4)?)
            });
            // The chunk names its plugin by the same ids as the plugin list, each 4 bytes reversed:
            // exact, where the insert's plugin index isn't in older sessions.
            let by_ids = chunk.and_then(|c| c.get(8..20)).and_then(|ids| {
                let key: Vec<u8> = ids.chunks(4).flat_map(|w| w.iter().rev().copied()).collect();
                // Auto-Tune Live's chunk ids end `ATLv` where its list entry has `ZTat`: manufacturer and product still name it.
                plugins.iter().find(|(_, p, _)| *p == key).or_else(|| plugins.iter().find(|(_, p, _)| p.get(..8) == key.get(..8)))
            });
            // Past Pro Tools' 56-byte chunk header (size, version, four ids, a 32-byte name) is the
            // plugin's own data, which is what its VST3 / CLAP version reads. Only kept when the
            // chunk's ids name the plugin: the index fallback can be wrong, and another plugin's
            // settings must never reach it.
            let state = chunk.filter(|_| by_ids.is_some()).map(|c| c.get(AAX_HEADER..).unwrap_or(c).to_vec()).filter(|c| !c.is_empty());
            let (plugin, stereo_out) = match by_ids {
                Some((n, _, w)) => (n.clone(), *w),
                None => plugins.get(b.usize(s + 18, 2)?).map(|(n, _, w)| (n.clone(), *w))?,
            };
            // The insert's automation sits next to it, in the same insert slot.
            let automation = d
                .ancestors(s)
                .find(|x| x.kind == INSERT_SLOT)
                .map(|slot| d.children(slot.start).filter(|c| c.kind == PLUGIN_AUTOMATION).flat_map(|c| plugin_lanes(d, c.start)).collect())
                .unwrap_or_default();
            Some(PtxInsert { playlist: active.get(track)?.clone(), slot, plugin, state, bypassed, stereo_out, automation })
        })
        .collect()
}

/// The automated parameters in a [`PLUGIN_AUTOMATION`] block at `at`.
fn plugin_lanes(d: &Blocks, at: usize) -> Vec<PtxLane> {
    d.children(at)
        .filter(|c| c.kind == AUTOMATION_LANE)
        .filter_map(|lane| {
            let points = d.children(lane.start).find(|c| c.kind == BREAKPOINTS)?;
            let (pa, pz) = (points.start, points.end);
            let (name, _) = d.upto(lane.start).name(pz)?;
            let b = d.upto(pa);
            let p = pa + 9;
            let count = b.usize(p + 10, 4)?;
            if b.uint(p + 14, 2)? != 4 || count > pz.saturating_sub(p + 22) / 8 {
                return None;
            }
            let points = (0..count)
                .filter_map(|i| {
                    let o = p + 22 + i * 8;
                    let at = b.uint(o, 4)?;
                    let v = b.i32(o + 4)?;
                    Some((at, ((f64::from(v) + f64::from(1u32 << 30)) / f64::from(1u32 << 31)).clamp(0.0, 1.0) as f32))
                })
                .collect();
            Some(PtxLane { name, points })
        })
        // A one-point lane is a parameter merely enabled for automation: its value can disagree with
        // the plugin's saved settings (Waves H-Delay Mix), which already hold the static value.
        .filter(|l| !l.name.is_empty() && l.points.len() > 1)
        .collect()
}

/// The audio file a clip name comes from: `Beat-04.L` is a piece of `Beat.L`, `Take_12-01` of `Take_12`.
fn file_stem(clip: &str) -> String {
    let (base, side) = match clip.rsplit_once('.') {
        Some((b, s)) if s == "L" || s == "R" => (b, Some(s)),
        _ => (clip, None),
    };
    let base = match base.rsplit_once('-') {
        Some((b, n)) if !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) => b,
        _ => base,
    };
    side.map_or_else(|| base.to_string(), |s| format!("{base}.{s}"))
}

/// Lower-case letters and digits only, so `SSLGChannel` and `SSL G-Channel Stereo` compare.
fn squash(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

/// [`squash`] without a leading vendor name that one side has and the other doesn't
/// (`FabFilter Pro-Q 3` is listed as `Pro-Q 3`).
fn bare(s: &str) -> String {
    let q = squash(s);
    ["fabfilter"].iter().find_map(|v| q.strip_prefix(v).filter(|r| !r.is_empty())).map_or(q.clone(), str::to_string)
}

/// The installed plugin a Pro Tools plugin name stands for: the same name, or one that starts
/// with it (`H-Delay` -> `H-Delay Stereo`), ignoring case, spaces and punctuation, so newer
/// versions of a plugin match.
pub fn installed_match(name: &str, installed: &[(String, String)], stereo: bool) -> Option<String> {
    let want = bare(name);
    if let Some(found) = match_name(&want, installed, stereo) {
        return Some(found);
    }
    // A UAD-2 plugin (`UAD UA 1176LN Rev E`) stands for its native UADx version (`UADx 1176LN
    // Rev E Compressor`).
    let rest = want.strip_prefix("uad").filter(|r| !r.starts_with('x'))?;
    match_name(&format!("uadx{}", rest.strip_prefix("ua").unwrap_or(rest)), installed, stereo)
}

fn match_name(want: &str, installed: &[(String, String)], stereo: bool) -> Option<String> {
    let want = want.to_string();
    if want.is_empty() {
        return None;
    }
    let mut matches: Vec<&(String, String)> = installed.iter().filter(|(_, n)| bare(n) == want).collect();
    if matches.is_empty() {
        matches = installed.iter().filter(|(_, n)| bare(n).starts_with(&want)).collect();
    }
    if matches.is_empty() {
        // A newer version of the same plugin (Pro-Q 2 -> Pro-Q 4): the name without its version
        // number, then digits. The newest wins.
        let base = want.trim_end_matches(|c: char| c.is_ascii_digit());
        if base.len() >= 3 && base.len() < want.len() {
            matches = installed
                .iter()
                .filter(|(_, n)| bare(n).strip_prefix(base).is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit())))
                .collect();
            matches.sort_by_key(|(_, n)| std::cmp::Reverse(bare(n)));
        }
    }
    // Waves and others ship Mono and Stereo variants: take the one that fits the track.
    let fits = if stereo { "stereo" } else { "mono" };
    matches.iter().find(|(_, n)| squash(n).ends_with(fits)).or(matches.first()).map(|(id, _)| id.clone())
}

/// Installed VST3, CLAP and VST2 plugins as (id, name), from the hosts' saved scans.
pub fn installed_plugins() -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = soundcraft_vst3_host::cached().unwrap_or_default().into_iter().map(|d| (d.id, d.name)).collect();
    v.extend(soundcraft_clap_host::cached().unwrap_or_default().into_iter().map(|d| (d.id, d.name)));
    v.extend(soundcraft_vst2_host::cached().unwrap_or_default().into_iter().map(|d| (d.id, d.name)));
    v
}

/// Inserts plugin `id` on `track`, in `slot` when given (else the first free one).
/// [`insert_plugin`], then the session's automation for that insert (matched to the plugin's
/// parameters by name).
pub fn insert_plugin_with_lanes(e: &mut Engine, track: TrackId, slot: Option<usize>, id: &str, lanes: &[PtxLane]) {
    insert_plugin(e, track, slot, id);
    if lanes.is_empty() {
        return;
    }
    let Some(t) = e.session().track(track) else { return };
    let at = slot.filter(|&i| t.mixer.inserts.get(i).and_then(Option::as_ref).is_some_and(|x| x.plugin == id));
    let Some(i) = at.or_else(|| t.mixer.inserts.iter().rposition(|x| x.as_ref().is_some_and(|x| x.plugin == id))) else { return };
    if let Some(t) = e.session_mut().track_mut(track) {
        add_lanes(t, i, lanes);
    }
}

/// An AIR plugin's settings from Pro Tools' parameter list, as the installed AIR plugin's stored
/// parameter values. The list has no names, but its values (0..1 of each control) come in the
/// order the current AIR VST3s list their parameters (AIR Chorus' and Spring Reverb's
/// defaults match), so they map one to one when the counts agree (the plugin's `Program`
/// parameter aside). A redesigned plugin (Flanger, Phaser) has another count: none.
fn air_params(name: &str, id: &str, data: &[u8]) -> std::collections::BTreeMap<String, f32> {
    let mut out = std::collections::BTreeMap::new();
    if !name.starts_with("AIR ") || !data.starts_with(&[1, 1, 1, 1]) {
        return out;
    }
    let values: Vec<f64> = crate::ptx_settings::aax_named(data).into_iter().map(|(_, v)| v).collect();
    let Some(info) = crate::cmd::plugin_info(id) else { return out };
    let params: Vec<&soundcraft_dsp::ParamInfo> = info.params.iter().filter(|p| p.name != "Program").collect();
    if values.is_empty() || values.len() != params.len() || values.iter().any(|v| !(0.0..=1.0).contains(v)) {
        return out;
    }
    for (p, v) in params.into_iter().zip(values) {
        out.insert(p.id.to_string(), p.from_normalized(v as f32));
    }
    out
}

/// Lanes moved by the whole hours the import took off every clip ([`timeline_shift`]).
fn shifted(lanes: &[PtxLane], shift: u64) -> Vec<PtxLane> {
    lanes.iter().map(|l| PtxLane { name: l.name.clone(), points: l.points.iter().map(|&(at, v)| (at.saturating_sub(shift), v)).collect() }).collect()
}

/// The parameter a Pro Tools automation lane name stands for: the same name ignoring case and
/// punctuation, else one that starts with it or it starts with.
fn lane_param<'a>(info: &'a soundcraft_dsp::PluginInfo, name: &str) -> Option<&'a soundcraft_dsp::ParamInfo> {
    let want = squash(name);
    if want.is_empty() {
        return None;
    }
    info.params.iter().find(|p| squash(p.name) == want).or_else(|| {
        info.params.iter().find(|p| {
            let n = squash(p.name);
            !n.is_empty() && (n.starts_with(&want) || want.starts_with(&n))
        })
    })
}

/// Puts the session's automation for the insert in slot `i` on the track: each lane whose
/// parameter the plugin has, its values mapped from control travel to the parameter's range.
/// The parameter also gets a stored value (the first point's), since only stored parameters
/// follow automation.
fn add_lanes(t: &mut soundcraft_model::Track, i: usize, lanes: &[PtxLane]) {
    if lanes.is_empty() {
        return;
    }
    let (Ok(slot), Some(Some(ins))) = (u8::try_from(i), t.mixer.inserts.get(i)) else { return };
    let plugin = ins.plugin.clone();
    let Some(info) = crate::cmd::plugin_info(&plugin) else {
        log::warn!("{plugin}: no parameter list, its automation is left out");
        return;
    };
    for l in lanes {
        let Some(p) = lane_param(info, &l.name) else {
            log::warn!("{plugin}: no parameter for automation lane {:?}", l.name);
            continue;
        };
        let values: Vec<(Samples, f32)> =
            l.points.iter().map(|&(at, v)| (Samples::try_from(at).unwrap_or(Samples::MAX), p.from_normalized(v))).collect();
        if let (Some(&(_, first)), Some(Some(ins))) = (values.first(), t.mixer.inserts.get_mut(i)) {
            ins.params.entry(p.id.to_string()).or_insert(first);
        }
        let lane = t.lane_mut(&soundcraft_model::AutoParam::Plugin { slot, param: p.id.to_string() });
        lane.points.clear();
        for (at, v) in values {
            lane.set_point(at, v);
        }
    }
}

pub fn insert_plugin(e: &mut Engine, track: TrackId, slot: Option<usize>, id: &str) {
    let mut p = serde_json::json!({"track": track, "plugin": id});
    if let (Some(slot), Some(m)) = (slot, p.as_object_mut()) {
        m.insert("slot".into(), serde_json::json!(slot));
    }
    if let Err(err) = e.execute("mix.insert", &p) {
        e.message(format!("{id}: {err}"));
    }
}

/// Whether Auto-Tune Live inserts, and Auto-Tune Pro inserts whose settings can't be read, import as
/// Xpitch (the user's choice when such a session is opened).
static LIVE_AS_XPITCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Imports Auto-Tune Live as Xpitch (when it is installed) instead of Auto-Tune Pro.
pub fn set_live_as_xpitch(on: bool) {
    LIVE_AS_XPITCH.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether Xpitch is installed here.
pub fn xpitch_installed() -> bool {
    installed_match("Xpitch", &installed_plugins(), true).is_some()
}

/// An Auto-Tune Pro insert saved by an older Auto-Tune Pro, whose settings are encrypted (`01 01 00`,
/// then the encrypted data): the installed Auto-Tune Pro can't read them.
fn old_autotune_pro(ins: &PtxInsert) -> bool {
    ins.plugin == "Auto-Tune Pro" && ins.state.as_deref().is_some_and(|d| d.starts_with(&[1, 1, 0]))
}

/// Whether `ins` can become Xpitch: Auto-Tune Live, or an Auto-Tune Pro whose settings can't be read.
fn xpitch_candidate(ins: &PtxInsert) -> bool {
    ins.plugin == "Auto-Tune Live" || old_autotune_pro(ins)
}

/// What in the Pro Tools session at `path` could become Xpitch, as the question names it: Auto-Tune
/// Live, or an older Auto-Tune Pro; `None` when nothing.
pub fn xpitch_reason(path: &str) -> Option<&'static str> {
    let b = crate::io::read_file(path).ok().and_then(|raw| crate::ptx_blocks::open(&raw).ok())?;
    let inserts = parse(&b).inserts;
    if inserts.iter().any(|i| i.plugin == "Auto-Tune Live") {
        Some("Auto-Tune Live")
    } else if inserts.iter().any(old_autotune_pro) {
        Some("an older Auto-Tune Pro, whose settings can't be read here,")
    } else {
        None
    }
}

/// Xpitch's value texts for its Key parameter, as its state writes them.
const XPITCH_KEYS: [&str; 12] = ["C", "C#/Db", "D", "D#/Eb", "E", "F", "F#/Gb", "G", "G#/Ab", "A", "A#/Bb", "B"];

/// Xpitch's VST3 parameter ids (plain values: Key 0-11 from C, Scale 0 Major / 1 Minor, Transition
/// 0-1 for 0-100 with 0 instant, Pitch Shift Mode 0 Low Latency / 1 High Quality / 2 Realtime).
const XPITCH_KEY: &str = "322477887";
const XPITCH_SCALE: &str = "322547095";
const XPITCH_TRANSITION: &str = "441993146";
const XPITCH_MODE: &str = "11040722";

/// Xpitch's settings from Auto-Tune Pro's parameter values (key, scale, retune speed), where the
/// session's settings can be read: (key, scale, transition). Auto-Tune Pro's retune speed is 1 for
/// 0 ms and 0 for 400 ms, Xpitch's Transition the other way round.
fn xpitch_settings(at: &std::collections::BTreeMap<String, f32>) -> (Option<u8>, Option<u8>, Option<f32>) {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let key = at.get("2").map(|v| v.round().clamp(0.0, 11.0) as u8);
    let scale = at.get("1").copied().filter(|v| *v == 0.0 || *v == 1.0).map(|v| u8::from(v == 1.0));
    let transition = at.get("4").map(|x| (1.0 - x).clamp(0.0, 1.0));
    (key, scale, transition)
}

/// The text of `xml`'s attribute value that follows `before` (up to the closing quote) replaced.
fn xml_set(xml: &mut String, before: &str, value: &str) -> bool {
    let Some(at) = xml.find(before) else { return false };
    let start = at + before.len();
    let Some(len) = xml[start..].find('"') else { return false };
    xml.replace_range(start..start + len, value);
    true
}

/// Xpitch's state from a fresh `template` set to Realtime mode and instance group 0 (so every
/// Xpitch instance follows the same settings), with the key, scale and transition when known.
/// Its component state is `SCV3`, u32 LE length, `VC2!`, u32 LE XML length, the XML, a tail.
/// `None` when the state isn't Xpitch's.
fn xpitch_state(template: &[u8], key: Option<u8>, scale: Option<u8>, transition: Option<f32>) -> Option<Vec<u8>> {
    let rest = template.strip_prefix(b"SCV3")?;
    let comp_len = usize::try_from(u32::from_le_bytes(rest.get(..4)?.try_into().ok()?)).ok()?;
    let comp = rest.get(4..4usize.checked_add(comp_len)?)?;
    let after = rest.get(4 + comp_len..)?;
    let xml_len = usize::try_from(u32::from_le_bytes(comp.strip_prefix(b"VC2!")?.get(..4)?.try_into().ok()?)).ok()?;
    let mut xml = std::str::from_utf8(comp.get(8..8usize.checked_add(xml_len)?)?).ok()?.to_string();
    let tail = comp.get(8 + xml_len..)?;
    if !xml_set(&mut xml, "<PARAM id=\"paramPitchShiftMode\" value=\"", "Realtime") || !xml_set(&mut xml, "<INSTANCEGROUP group=\"", "0") {
        return None;
    }
    if let Some((k, name)) = key.and_then(|k| XPITCH_KEYS.get(usize::from(k)).map(|n| (k, *n))) {
        xml_set(&mut xml, "<PARAM id=\"paramScaleRoot\" value=\"", name);
        xml_set(&mut xml, "<Scale root=\"", &k.to_string());
    }
    if let Some(sc) = scale {
        xml_set(&mut xml, "<PARAM id=\"paramScaleType\" value=\"", if sc == 0 { "Major" } else { "Minor" });
        xml_set(&mut xml, "type=\"", &sc.to_string());
    }
    if let Some(t) = transition {
        xml_set(&mut xml, "<PARAM id=\"paramSpeed\" value=\"", &format!("{t:?}"));
    }
    let mut new_comp = b"VC2!".to_vec();
    new_comp.extend_from_slice(&u32::try_from(xml.len()).ok()?.to_le_bytes());
    new_comp.extend_from_slice(xml.as_bytes());
    new_comp.extend_from_slice(tail);
    let mut state = b"SCV3".to_vec();
    state.extend_from_slice(&u32::try_from(new_comp.len()).ok()?.to_le_bytes());
    state.extend_from_slice(&new_comp);
    state.extend_from_slice(after);
    Some(state)
}

/// Puts each insert's plugin on its imported track(s), slotted ones first, with the settings
/// Pro Tools saved (a plugin that can't read them starts from its defaults), and returns the
/// plugins with no installed match.
fn place_plugins(s: &mut Session, inserts: &[PtxInsert], tracks: &HashMap<String, (TrackId, String)>, shift: u64) -> Vec<MissingPlugin> {
    let installed = installed_plugins();
    // The same few plugin names come back on hundreds of inserts: each name is matched once.
    let mut memo: HashMap<(String, bool), Option<String>> = HashMap::new();
    let mut find =
        |name: &str, stereo: bool| memo.entry((name.to_string(), stereo)).or_insert_with(|| installed_match(name, &installed, stereo)).clone();
    // Every matched plugin's default state that the settings need, made side by side up front (a
    // child process each).
    let wanted: Vec<String> = inserts
        .iter()
        .filter_map(|i| {
            let data = i.state.as_deref()?;
            let variant = crate::ptx_settings::is_autotune_variant(&i.plugin);
            let id = find(if variant { "Auto-Tune Pro" } else { &i.plugin }, true)?;
            (variant || crate::ptx_settings::takes_converted(&id, data)).then_some(id)
        })
        .collect();
    crate::ptx_settings::prefetch_fresh(&wanted);
    let mut templates: HashMap<String, Option<Vec<u8>>> = HashMap::new();
    let mut ordered: Vec<&PtxInsert> = inserts.iter().collect();
    ordered.sort_by_key(|i| i.slot.is_none());
    let mut missing: Vec<MissingPlugin> = Vec::new();
    for ins in ordered {
        let targets: Vec<(TrackId, Option<usize>)> = tracks.values().filter(|(_, pl)| *pl == ins.playlist).map(|(id, _)| (*id, ins.slot)).collect();
        if targets.is_empty() {
            continue;
        }
        let mono = targets.first().and_then(|(t, _)| s.track(*t)).is_some_and(|t| t.format.channels() == 1);
        // A mono-in/stereo-out insert takes the plugin's stereo version.
        let stereo = !mono || ins.stereo_out;
        let lanes = shifted(&ins.automation, shift);
        // Auto-Tune Live (and an older Auto-Tune Pro) becomes Xpitch when the user chose that, with
        // the settings that can be read.
        if xpitch_candidate(ins)
            && LIVE_AS_XPITCH.load(std::sync::atomic::Ordering::Relaxed)
            && let Some(id) = find("Xpitch", stereo)
        {
            // An older Auto-Tune Pro's settings are encrypted: none (the shared group sets them once).
            let at = ins.state.as_deref().filter(|_| !old_autotune_pro(ins)).map(crate::ptx_settings::autotune_params).unwrap_or_default();
            let (key, scale, transition) = xpitch_settings(&at);
            // Realtime mode (no latency) and instance group 0, written into the state so the editor opens on them.
            let fresh = templates.entry(id.clone()).or_insert_with(|| crate::ptx_settings::fresh_state(&id));
            let state = fresh.as_deref().and_then(|f| xpitch_state(f, key, scale, transition));
            let mut params = std::collections::BTreeMap::from([(XPITCH_MODE.to_string(), 2.0)]);
            if let Some(k) = key {
                params.insert(XPITCH_KEY.to_string(), f32::from(k));
            }
            if let Some(sc) = scale {
                params.insert(XPITCH_SCALE.to_string(), f32::from(sc));
            }
            if let Some(t) = transition {
                params.insert(XPITCH_TRANSITION.to_string(), t);
            }
            for (track, slot) in targets {
                let Some(t) = s.track_mut(track) else { continue };
                let slots = &mut t.mixer.inserts;
                let free = slot.filter(|&i| slots.get(i).is_some_and(Option::is_none)).or_else(|| slots.iter().position(Option::is_none));
                if let Some(i) = free
                    && let Some(cell) = slots.get_mut(i)
                {
                    let mut insert = soundcraft_model::Insert::new(id.clone());
                    insert.state = state.as_deref().map(|b| soundcraft_model::b64::encode(b).into());
                    insert.params = params.clone().into();
                    insert.preset = format!("from {}", ins.plugin);
                    insert.bypass = ins.bypassed;
                    *cell = Some(insert);
                    add_lanes(t, i, &lanes);
                }
            }
            continue;
        }
        // Every other Auto-Tune becomes Auto-Tune Pro, with the settings that can be read.
        let variant = crate::ptx_settings::is_autotune_variant(&ins.plugin);
        // Pro Tools' own EQ3 and Dyn3 become SoundCraft's built-in EQ and dynamics, with the
        // session's settings.
        // An installed plugin of the same name is the real thing: it wins.
        let use_stock = find(&ins.plugin, stereo).is_none();
        if let Some((builtin, params)) = ins.state.as_deref().filter(|_| use_stock).and_then(|d| crate::ptx_stock::stock_plugin(&ins.plugin, d)) {
            for (track, slot) in targets {
                let Some(t) = s.track_mut(track) else { continue };
                let slots = &mut t.mixer.inserts;
                let free = slot.filter(|&i| slots.get(i).is_some_and(Option::is_none)).or_else(|| slots.iter().position(Option::is_none));
                if let Some(i) = free
                    && let Some(cell) = slots.get_mut(i)
                {
                    let mut insert = soundcraft_model::Insert::new(builtin.to_string());
                    insert.params = params.clone().into();
                    insert.preset = format!("from {}", ins.plugin);
                    insert.bypass = ins.bypassed;
                    *cell = Some(insert);
                    add_lanes(t, i, &lanes);
                }
            }
            continue;
        }
        let matched = find(if variant { "Auto-Tune Pro" } else { &ins.plugin }, stereo);
        match matched {
            Some(id) => {
                let (state, params) = if variant {
                    // The older Auto-Tune versions' sound is Auto-Tune Pro's Classic Mode.
                    let fresh = templates.entry(id.clone()).or_insert_with(|| crate::ptx_settings::fresh_state(&id));
                    let params = ins.state.as_deref().map(crate::ptx_settings::autotune_params).unwrap_or_default();
                    // Written into the state too, so the editor opens on them (they are also sent to the plugin).
                    (fresh.as_deref().and_then(|f| crate::ptx_settings::autotune_state(f, &params)), params)
                } else if let Some(p) = ins.state.as_deref().map(|d| air_params(&ins.plugin, &id, d)).filter(|p| !p.is_empty()) {
                    // AIR: the values go to the plugin's parameters (its own state is not readable).
                    (None, p)
                } else {
                    (ins.state.as_deref().and_then(|c| crate::ptx_settings::convert(&id, c, &mut templates)), Default::default())
                };
                for (track, slot) in targets {
                    let Some(t) = s.track_mut(track) else { continue };
                    let slots = &mut t.mixer.inserts;
                    let free = slot.filter(|&i| slots.get(i).is_some_and(Option::is_none)).or_else(|| slots.iter().position(Option::is_none));
                    if let Some(i) = free
                        && let Some(cell) = slots.get_mut(i)
                    {
                        let mut insert = soundcraft_model::Insert::new(id.clone());
                        insert.state = state.as_deref().map(|b| soundcraft_model::b64::encode(b).into());
                        insert.params = params.clone().into();
                        if variant {
                            insert.preset = format!("from {}", ins.plugin);
                        }
                        insert.bypass = ins.bypassed;
                        insert.stereo = mono && ins.stereo_out;
                        *cell = Some(insert);
                        add_lanes(t, i, &lanes);
                    }
                }
            }
            None => {
                // A null placeholder holds the slot (shown faded, passes audio); the targets name
                // the slot it took, so a substitute picked later replaces it.
                let targets: Vec<(TrackId, Option<usize>)> = targets
                    .into_iter()
                    .map(|(track, slot)| {
                        let Some(t) = s.track_mut(track) else { return (track, slot) };
                        let slots = &mut t.mixer.inserts;
                        let free = slot.filter(|&i| slots.get(i).is_some_and(Option::is_none)).or_else(|| slots.iter().position(Option::is_none));
                        match free.and_then(|i| slots.get_mut(i).map(|c| (i, c))) {
                            Some((i, cell)) => {
                                let mut insert = soundcraft_model::Insert::missing(&ins.plugin);
                                insert.bypass = ins.bypassed;
                                *cell = Some(insert);
                                (track, Some(i))
                            }
                            None => (track, slot),
                        }
                    })
                    .collect();
                let auto: Vec<_> = targets.iter().filter(|_| !lanes.is_empty()).map(|&(t, sl)| (t, sl, lanes.clone())).collect();
                match missing.iter_mut().find(|m| m.name == ins.plugin) {
                    Some(m) => {
                        m.targets.extend(targets);
                        m.lanes.extend(auto);
                    }
                    None => missing.push(MissingPlugin { name: ins.plugin.clone(), targets, lanes: auto }),
                }
            }
        }
    }
    missing
}

/// The route for a Pro Tools path name, making its bus the first time. An output bus is the main
/// output when it's `main` (the master fader's output, or any output bus when there's no master
/// fader). Any other output bus becomes a bus named after it, like an internal one, so tracks
/// that take that path as their input (a print track) hear it. Names not in the bus list
/// (hardware inputs) give none.
fn path_route(s: &mut Session, paths: &[PtxPath], main: Option<&str>, busses: &mut HashMap<String, BusId>, name: &str) -> Option<Route> {
    let path = paths.iter().find(|p| p.name == name)?;
    if path.hardware && main.is_none_or(|m| m == name) {
        return Some(Route::Main);
    }
    if let Some(&id) = busses.get(name) {
        return Some(Route::Bus(id));
    }
    // Bus names here ignore case; Pro Tools' don't (`bus 1-2` and `Bus 1-2` are two busses).
    let mut unique = name.to_string();
    let mut n = 2;
    while s.bus_by_name(&unique).is_some() {
        unique = format!("{name} ({n})");
        n += 1;
    }
    let id = s.add_bus(&unique, ChannelFormat::for_channels(path.channels));
    busses.insert(name.to_string(), id);
    Some(Route::Bus(id))
}

/// The output of the session's first master fader: the main output.
fn master_output(ptx: &Ptx) -> Option<String> {
    ptx.kinds.iter().position(|&k| k == 5).and_then(|i| ptx.routes.get(i)?.output.clone())
}

/// The listed track that is the main output's master fader.
fn main_master(ptx: &Ptx, main: Option<&str>) -> Option<usize> {
    let main = main?;
    ptx.kinds.iter().zip(&ptx.routes).position(|(&k, r)| k == 5 && r.output.as_deref() == Some(main))
}

/// Routes the imported tracks as the session had them: each track's output and sends, and the
/// bus each track listens to (hardware inputs are left alone).
fn place_routes(s: &mut Session, ptx: &Ptx, tracks: &HashMap<String, (TrackId, String)>, shift: u64) {
    let main = master_output(ptx);
    let mut busses: HashMap<String, BusId> = HashMap::new();
    for (route, playlist) in ptx.routes.iter().zip(&ptx.active) {
        let ids: Vec<TrackId> = tracks.values().filter(|(_, pl)| pl == playlist).map(|(id, _)| *id).collect();
        if ids.is_empty() {
            continue;
        }
        // A stereo track that came in as two mono tracks keeps its hard left and right.
        let single = ids.len() == 1;
        let mut to = |n: &str| path_route(s, &ptx.paths, main.as_deref(), &mut busses, n);
        let output = route.output.as_deref().and_then(&mut to);
        let input = route.input.as_deref().and_then(&mut to).filter(|r| matches!(r, Route::Bus(_)));
        let sends: Vec<SendSlot> = route
            .sends
            .iter()
            .filter_map(|(n, db)| {
                let mut send = SendSlot::new(to(n)?);
                send.level_db = db.clamp(-144.0, 12.0);
                Some(send)
            })
            .collect();
        for id in ids {
            let Some(t) = s.track_mut(id) else { continue };
            // A master fader's output is the main mix itself.
            if let Some(o) = &output
                && t.kind != TrackKind::Master
            {
                t.mixer.output = o.clone();
            }
            if let Some(i) = &input {
                t.mixer.input = i.clone();
            }
            if let Some(db) = route.fader_db {
                t.mixer.volume_db = db.clamp(-144.0, 12.0);
            }
            if let (Some(pan), true) = (route.pan, single) {
                t.mixer.pan = pan_for(pan, t.mixer.pan.len());
            }
            for (slot, send) in t.mixer.sends.iter_mut().zip(&sends) {
                *slot = Some(send.clone());
            }
            let lane = |t: &mut soundcraft_model::Track, p: soundcraft_model::AutoParam, pts: &[(u64, f32)]| {
                if pts.is_empty() {
                    return;
                }
                let l = t.lane_mut(&p);
                l.points.clear();
                for &(at, db) in pts {
                    l.set_point(Samples::try_from(at.saturating_sub(shift)).unwrap_or(Samples::MAX), db);
                }
            };
            lane(t, soundcraft_model::AutoParam::Volume, &route.fader_auto);
            // Sends keep their order (a send whose bus is unknown is left out, as above).
            let kept = route.sends.iter().zip(&route.send_auto).filter(|((n, _), _)| ptx.paths.iter().any(|p| p.name == *n)).map(|(_, a)| a);
            for (i, pts) in kept.enumerate().take(t.mixer.sends.len()) {
                if let Ok(i) = u8::try_from(i) {
                    lane(t, soundcraft_model::AutoParam::SendLevel(i), pts);
                }
            }
        }
    }
}

/// SoundCraft panners (-1 to 1) for a track with `n` of them from Pro Tools' two panners. A
/// mono Pro Tools track has only the first; a stereo one squeezed onto a mono track pans to the
/// middle of its two.
fn pan_for((left, right): (i32, i32), n: usize) -> Vec<f32> {
    let unit = |v: i32| v as f32 / 100.0;
    match (n, right) {
        (1, 0) => vec![unit(left)],
        (1, _) => vec![unit(left + right) / 2.0],
        _ => vec![unit(left), unit(right)],
    }
}

/// For sessions that don't say which playlist each track plays: per family of takes (`VERSE`,
/// `VERSE.01`, `VERSE.dup2.03`, `hk-2`...) the playlist with the most clips.
fn best_per_family(placements: &[PtxPlacement]) -> std::collections::HashSet<&str> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for p in placements {
        *counts.entry(p.playlist.as_str()).or_default() += 1;
    }
    let mut best: HashMap<String, (usize, &str)> = HashMap::new();
    for (&pl, &n) in &counts {
        let slot = best.entry(family(pl)).or_insert((0, pl));
        if (n, pl) > *slot {
            *slot = (n, pl);
        }
    }
    best.values().map(|&(_, pl)| pl).collect()
}

/// A playlist's family: its name without take suffixes (`.01`, `.dup2`, `-2`), so the takes of
/// one part group together.
fn family(name: &str) -> String {
    let mut s = name;
    while let Some((head, tail)) = s.rsplit_once(['.', '-']) {
        let digits = tail.strip_prefix("dup").unwrap_or(tail);
        if head.is_empty() || digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            break;
        }
        s = head;
    }
    s.to_string()
}

fn audio_file(dir: &Path, stem: &str) -> Option<PathBuf> {
    ["wav", "WAV", "aif", "aiff"].iter().map(|ext| dir.join(format!("{stem}.{ext}"))).find(|p| file_found(p))
}

/// A file name without its audio extension, if it has one.
fn sound_base(file: &str) -> Option<&str> {
    file.rsplit_once('.').filter(|(_, x)| ["wav", "aif", "aiff"].iter().any(|k| x.eq_ignore_ascii_case(k))).map(|(b, _)| b)
}

/// Lower case, outer spaces trimmed, spaces as underscores: copied sessions' files can lose a
/// leading space or have their spaces turned to underscores (` Vox.01_162` is `Vox.01_162.wav`).
fn loose(s: &str) -> String {
    s.trim().to_lowercase().replace(' ', "_")
}

/// `Beat.2.L` -> `Beat.L`: the name without a `.<digits>` that sits before the `.L`/`.R` side.
fn unnumbered(name: &str) -> Option<String> {
    let (rest, side) = name.rsplit_once('.').filter(|(_, x)| *x == "L" || *x == "R")?;
    let (base, num) = rest.rsplit_once('.')?;
    (!num.is_empty() && num.bytes().all(|c| c.is_ascii_digit())).then(|| format!("{base}.{side}"))
}

/// The `.<take>_<file number>` that ends a recorded file's name (`Vox.191_464` -> `.191_464`). It
/// outlives renaming the track the take was recorded on.
fn take_tag(name: &str) -> Option<&str> {
    let (_, tail) = name.rsplit_once('.')?;
    let (take, id) = tail.split_once('_')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    (digits(take) && digits(id)).then(|| &name[name.len() - tail.len() - 1..])
}

/// A clip's audio file in `dir`: by its name's stem; else by the file the session lists for it
/// (`listed`); else the one file in `entries` (the folder's file names) matching either [`loose`]ly;
/// else the one ending with the same [`take_tag`] (the take was recorded on a track since renamed).
fn find_audio(dir: &Path, entries: &[String], stem: &str, listed: Option<&str>) -> Option<PathBuf> {
    // A listed name with control characters is a folder record that holds other names, not a file name.
    let listed = listed.filter(|l| !l.chars().any(char::is_control)).map(|l| sound_base(l).unwrap_or(l));
    // The file the session lists for the clip, when it is there and on the clip's side.
    let side = |n: &str| n.rsplit_once('.').map(|(_, x)| x.to_string()).filter(|x| x == "L" || x == "R");
    if let Some(p) = listed.filter(|l| side(stem).is_none_or(|x| side(l) == Some(x))).and_then(|l| audio_file(dir, l)) {
        return Some(p);
    }
    if let Some(p) = audio_file(dir, stem) {
        return Some(p);
    }
    let bases: Vec<(&str, &str)> = entries.iter().filter_map(|e| sound_base(e).map(|b| (e.as_str(), b))).collect();
    let only = |hits: Vec<&str>| match hits[..] {
        [one] => Some(dir.join(one)).filter(|p| file_found(p)),
        _ => None,
    };
    // A copy that lost its leading space or its spaces still goes by the clip's name.
    if let Some(p) = only(bases.iter().filter(|(_, b)| loose(b) == loose(stem)).map(|(e, _)| *e).collect()) {
        return Some(p);
    }
    if let Some(p) = listed.and_then(|l| audio_file(dir, l)) {
        return Some(p);
    }
    let names: Vec<&str> = listed.into_iter().chain([stem]).collect();
    // Last resort: a playlist copy's `.2` before the side (`Beat.2.L`) is not in the file's name (`Beat.L`).
    let alts: Vec<String> = names.iter().filter_map(|n| unnumbered(n)).collect();
    names
        .iter()
        .copied()
        .chain(alts.iter().map(String::as_str))
        .find_map(|n| only(bases.iter().filter(|(_, b)| loose(b) == loose(n)).map(|(e, _)| *e).collect()))
        .or_else(|| {
            names.iter().find_map(|n| take_tag(n.trim()).and_then(|t| only(bases.iter().filter(|(_, b)| b.ends_with(t)).map(|(e, _)| *e).collect())))
        })
}

/// How far the import moves every clip back: whole hours of the earliest clip (a session starting
/// at the usual 1-hour mark starts at zero), else nothing. Pro Tools positions are at `sr`.
fn timeline_shift(first: u64, sr: SampleRate) -> u64 {
    let hour = u64::from(sr.hz()) * 3600;
    first.checked_div(hour).map_or(0, |h| h * hour)
}

/// Sets the session's tempo (and meter) from the file; says what it set, for the import message.
/// A session that holds no tempo keeps the default.
///
/// Bar 1 goes where Pro Tools has it. Clip positions stay Pro Tools' own sample positions (less
/// `shift`, the whole hours [`timeline_shift`] takes off every clip, normally 0), and timeline
/// sample 0 stays sample 0; the tempo map's origin puts bar 1 beat 1 at the song start less the
/// same `shift`, so a clip lands on the bar and beat Pro Tools shows for it. Clips before the song
/// start sit in the bars before bar 1. A song start before `shift` (not seen in sample sessions)
/// leaves bar 1 at the start of the timeline.
fn apply_tempo(s: &mut Session, t: &PtxTempo, shift: u64) -> String {
    let plays = t.plays();
    let Some(&(_, first)) = plays.first() else {
        return format!("no tempo in the file (kept {} BPM)", show_bpm(s.tempo.tempo_at_tick(0)));
    };
    let set = plays.iter().filter(|&&(tick, bpm)| s.tempo.set_tempo(tick, bpm).is_ok()).count();
    if let Some((n, d)) = t.meter {
        // A meter the map can't hold leaves 4/4.
        if s.tempo.set_meter(0, n, d).is_err() {
            return format!("tempo {} BPM (meter {n}/{d} not supported, kept 4/4)", show_bpm(first));
        }
    }
    let from = if t.conductor == Some(false) { "manual tempo" } else { "tempo ruler" };
    let mut note = format!("tempo {} BPM ({from}", show_bpm(first));
    if set > 1 {
        note.push_str(&format!(", {} tempo changes", set - 1));
    }
    note.push(')');
    if let Some(at) = t.song_start.filter(|&v| v > 0) {
        match at.checked_sub(shift).and_then(|v| Samples::try_from(v).ok()) {
            Some(origin) => {
                s.tempo.set_origin(origin);
                note.push_str(&format!("; bar 1 at sample {} as in Pro Tools", s.tempo.origin()));
            }
            None => note.push_str(&format!("; bar 1 sits at sample {at} in Pro Tools, before the session start, here it starts the timeline")),
        }
    }
    note
}

/// The audio file for a clip's stem (and the file the session lists for it), with the channel to
/// take: a `.L` / `.R` clip whose file has no side of its own (`Beat.L` in `Beat.wav`, found by
/// name or listed by the session) plays that channel of it.
fn audio_for(dir: &Path, entries: &[String], stem: &str, listed: Option<&str>) -> Option<(PathBuf, Option<usize>)> {
    let side = stem.rsplit_once('.').filter(|(_, x)| *x == "L" || *x == "R");
    let file = find_audio(dir, entries, stem, listed).or_else(|| side.and_then(|(base, _)| find_audio(dir, entries, base, None)))?;
    let own_side = file.file_stem().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".L") || n.ends_with(".R"));
    let pick = side.filter(|_| !own_side).map(|(_, x)| usize::from(x == "R"));
    Some((file, pick))
}

/// An audio file as read for an import.
enum Decoded {
    Audio(u32, soundcraft_audio_io::FileFormat, soundcraft_audio_io::AudioBuffer),
    /// Every byte zero (a damaged copy): this many bytes.
    Blank(usize),
    Failed,
}

/// Reads and decodes `files`, a few at a time (the import's slowest part, disk and decoding).
fn decode_all(files: Vec<PathBuf>) -> HashMap<PathBuf, Decoded> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8).min(files.len().max(1));
    let out = std::sync::Mutex::new(HashMap::new());
    std::thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| {
                while let Some(file) = files.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let d = match read_file(file) {
                        Ok(bytes) => {
                            let ext = file.extension().and_then(|x| x.to_str()).map(str::to_ascii_lowercase);
                            match soundcraft_audio_io::decode(&bytes, ext.as_deref()) {
                                Ok((info, buf)) => Decoded::Audio(info.sample_rate, info.format, buf),
                                Err(_) if !bytes.is_empty() && bytes.iter().all(|&x| x == 0) => Decoded::Blank(bytes.len()),
                                Err(_) => Decoded::Failed,
                            }
                        }
                        Err(_) => Decoded::Failed,
                    };
                    out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(file.clone(), d);
                }
            });
        }
    });
    out.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Opens a Pro Tools session as a new, unsaved session: one mono audio track per playlist and
/// side (`.L` / `.R`), with each clip placed where Pro Tools has it. Returns the files it could
/// not find. A session starting at the usual 1-hour mark is moved to start at zero.
pub fn open_ptx(e: &mut Engine, path: &str) -> Result<Vec<String>> {
    let bytes = crate::ptx_blocks::open(&read_file(path)?).map_err(|err| EngineError::Io(format!("{path}: {err}")))?;
    let ptx = parse(&bytes);
    if ptx.placements.is_empty() && ptx.active.is_empty() {
        let why = ptx.warnings.first().map_or_else(|| "its layout is not one that is read".to_string(), Clone::clone);
        return Err(EngineError::Io(format!("{path}: no tracks or audio clips found ({why})")));
    }
    let folder = Path::new(path).parent().map(Path::to_path_buf).unwrap_or_default();
    let dir = folder.join("Audio Files");
    let name = Path::new(path).file_stem().map_or_else(|| "Pro Tools Session".into(), |n| n.to_string_lossy().into_owned());
    let mut s = Session { name, ..Session::default() };
    // Keyed by stem and the file the session lists for it: renamed clips can share a stem.
    let mut sources: HashMap<(String, Option<usize>), Option<SourceId>> = HashMap::new();
    let entries: Vec<String> = crate::io::list_dir(&dir);
    // Track name -> the track and the playlist it holds.
    let mut tracks: HashMap<String, (TrackId, String)> = HashMap::new();
    let mut missing = Vec::new();
    let mut blank: Vec<String> = Vec::new();
    let mut rate_set = false;
    // Which playlists load: the ones tracks play, in track order, when the session lists them;
    // else one per family of takes. Unused takes are not loaded.
    let order: HashMap<&str, usize> = ptx.active.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
    // Playlists the session lists (modern) or names tracks after (classic) play. Classic sessions
    // can't be sure: families of takes with no such playlist (tracks renamed since) add their
    // best take, so their audio isn't lost. Modern sessions list exactly what plays.
    let mut chosen: std::collections::HashSet<&str> = order.keys().copied().collect();
    if ptx.profile.adds_best_takes() {
        let covered: std::collections::HashSet<String> =
            ptx.placements.iter().filter(|p| order.contains_key(p.playlist.as_str())).map(|p| family(&p.playlist)).collect();
        chosen.extend(best_per_family(&ptx.placements).into_iter().filter(|pl| !covered.contains(&family(pl))));
    }
    let mut placements: Vec<&PtxPlacement> = ptx.placements.iter().filter(|p| chosen.contains(p.playlist.as_str())).collect();
    // Muted clips go down first: one left under a playing clip (a mono vocal muted on a stereo
    // beat, In A Mix) must not cut into the clips that play over it.
    placements.sort_by_key(|p| (order.get(p.playlist.as_str()).copied().unwrap_or(usize::MAX), !p.muted));
    let first = placements.iter().map(|p| p.position).min().unwrap_or(0);
    let side_of = |p: &PtxPlacement| ptx.clips.get(p.clip).and_then(|c| c.name.rsplit_once('.')).map(|(_, s)| s).filter(|s| *s == "L" || *s == "R");
    // A stereo track's clips come as .L / .R pairs: those playlists become two mono tracks (a few
    // mono clips among them play on both sides). A mono track that holds a few .L or .R pieces
    // stays one track.
    let stereo: std::collections::HashSet<&str> = ptx
        .placements
        .iter()
        .map(|p| p.playlist.as_str())
        .filter(|pl| {
            let sides: Vec<Option<&str>> = ptx.placements.iter().filter(|p| p.playlist == *pl).map(side_of).collect();
            let sided = sides.iter().filter(|s| s.is_some()).count();
            sided * 2 > sides.len() && sides.contains(&Some("L")) && sides.contains(&Some("R"))
        })
        .collect();
    // Every track the session lists, in order, clips or not (aux and effects returns too); the
    // master is the session's own.
    // The master fader on the main output: the one SoundCraft's master track stands for (it
    // processes the main mix; master faders on other paths have nothing to stand for them).
    let main = master_output(&ptx);
    let mut unplaced_masters = Vec::new();
    for (i, (name, kind)) in ptx.active.iter().zip(&ptx.kinds).enumerate() {
        let (kind, channels) = match kind {
            5 if main_master(&ptx, main.as_deref()) == Some(i) => (TrackKind::Master, 2),
            5 => {
                unplaced_masters.push(name.clone());
                continue;
            }
            2 => (TrackKind::Aux, 2),
            10 => (TrackKind::Folder, 2),
            _ => (TrackKind::Audio, 1),
        };
        let split = kind == TrackKind::Audio && stereo.contains(name.as_str());
        let names = if split { vec![format!("{name} L"), format!("{name} R")] } else { vec![name.clone()] };
        for track_name in names {
            if let std::collections::hash_map::Entry::Vacant(slot) = tracks.entry(track_name) {
                let id = s.add_track(kind, ChannelFormat::for_channels(channels), Some(slot.key()));
                slot.insert((id, name.clone()));
            }
        }
    }
    // Every audio file the clips use, read and decoded side by side (a few threads), once each.
    let decoded = {
        let mut files: Vec<PathBuf> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for p in &placements {
            let Some(clip) = ptx.clips.get(p.clip).filter(|c| c.offset < PT_TICK_ZERO) else { continue };
            let stem = file_stem(&clip.name);
            if !seen.insert((stem.clone(), clip.file)) {
                continue;
            }
            let listed = clip.file.and_then(|f| ptx.files.get(f)).map(String::as_str);
            if let Some((f, _)) = audio_for(&dir, &entries, &stem, listed)
                && !files.contains(&f)
            {
                files.push(f);
            }
        }
        decode_all(files)
    };
    for p in placements {
        let Some(clip) = ptx.clips.get(p.clip) else { continue };
        // A clip group: its offset slot holds a timeline tick, and it has no audio file of its own
        // (the name fallback would pick an unrelated file and start it past the file's end).
        if clip.offset >= PT_TICK_ZERO {
            continue;
        }
        let stem = file_stem(&clip.name);
        let key = (stem.clone(), clip.file);
        let src = match sources.get(&key) {
            Some(src) => *src,
            None => {
                let listed = clip.file.and_then(|f| ptx.files.get(f)).map(String::as_str);
                let found = audio_for(&dir, &entries, &stem, listed);
                let loaded = found.and_then(|(file, pick)| {
                    let (rate, format, mut buf) = match decoded.get(&file)? {
                        Decoded::Audio(rate, format, buf) => (*rate, *format, buf.clone()),
                        // A file whose bytes are all zero (a damaged copy: no header, no audio): keep its
                        // clips as silence, 24-bit mono, so the takes and comps still show.
                        Decoded::Blank(len) => {
                            let rate = if rate_set { s.sample_rate.hz() } else { 48_000 };
                            blank.push(file.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()));
                            (rate, soundcraft_audio_io::FileFormat::Wav, soundcraft_audio_io::AudioBuffer::new(rate, 1, len / 3))
                        }
                        Decoded::Failed => return None,
                    };
                    // A mono file has no sides: it plays as it is.
                    if let Some(ch) = pick
                        && buf.channels.len() >= 2
                    {
                        buf.channels = vec![buf.channels.swap_remove(ch)];
                    }
                    if !rate_set {
                        // The first file sets the session rate; Pro Tools positions count at that rate.
                        if let Ok(r) = SampleRate::new(rate) {
                            s.sample_rate = r;
                        }
                        rate_set = true;
                    }
                    Some(add_source(&mut s, &stem, buf, Some(&file.to_string_lossy()), format))
                });
                if loaded.is_none() {
                    missing.push(format!("{stem} (clip {})", clip.name));
                }
                sources.insert(key, loaded);
                loaded
            }
        };
        let Some(src) = src else { continue };
        let is_stereo = stereo.contains(p.playlist.as_str());
        let sides: Vec<Option<&str>> = match side_of(p) {
            Some(side) if is_stereo => vec![Some(side)],
            None if is_stereo => vec![Some("L"), Some("R")],
            _ => vec![None],
        };
        for side in sides {
            let track_name = side.map_or_else(|| p.playlist.clone(), |side| format!("{} {side}", p.playlist));
            let track = tracks
                .entry(track_name.clone())
                .or_insert_with(|| (s.add_track(TrackKind::Audio, ChannelFormat::for_channels(1), Some(&track_name)), p.playlist.clone()))
                .0;
            let origin = timeline_shift(first, s.sample_rate);
            let frames = s.source(src).map_or(0, |x| x.frames);
            let length = if clip.length > 0 { clip.length } else { frames.saturating_sub(clip.offset) };
            let to = |v: u64| Samples::try_from(v).unwrap_or(Samples::MAX);
            let id = s.new_clip_id();
            let mut placed = Clip::audio(id, clip.name.clone(), src, to(clip.offset), to(p.position.saturating_sub(origin)), to(length));
            placed.muted = p.muted;
            crate::edit::place_clip(&mut s, track, placed);
        }
    }
    s.folder = Some(folder);
    // Track colours the session set (both sides of a split stereo track take it).
    for (id, pl) in tracks.values() {
        let color = ptx.active.iter().position(|n| n == pl).and_then(|i| ptx.colors.get(i).copied().flatten());
        if let (Some(c), Some(t)) = (color, s.track_mut(*id)) {
            t.color = palette_color(c);
        }
    }
    // A stereo track came in as two mono tracks: pan them hard left and right, as its sides were.
    for (name, (id, pl)) in &tracks {
        let pan = if *name == format!("{pl} L") {
            -1.0
        } else if *name == format!("{pl} R") {
            1.0
        } else {
            continue;
        };
        if let Some(t) = s.track_mut(*id) {
            t.mixer.pan = vec![pan];
        }
    }
    // The rate is final here (the first file set it), so this is the shift every clip took.
    let shift = timeline_shift(first, s.sample_rate);
    place_routes(&mut s, &ptx, &tracks, shift);
    let tempo_note = apply_tempo(&mut s, &ptx.tempo, shift);
    let missing_plugins = place_plugins(&mut s, &ptx.inserts, &tracks, shift);
    e.replace_session(s);
    e.path = None;
    e.missing_plugins = missing_plugins;
    e.message(format!(
        "Pro Tools {} session, read with the {} profile, {tempo_note}",
        ptx.version.as_deref().unwrap_or("(version not written)"),
        ptx.profile.label()
    ));
    let fades = ptx.fades.iter().filter(|f| chosen.contains(f.playlist.as_str())).count();
    if fades > 0 {
        e.message(format!("{fades} fades are not imported yet: clips start and stop without them"));
    }
    for name in &unplaced_masters {
        e.message(format!("master fader {name:?} is not on the main output: not imported"));
    }
    for w in &ptx.warnings {
        e.message(format!("ptx import warning: {w}"));
    }
    for m in &missing {
        e.message(format!("missing media: {m}"));
    }
    if !blank.is_empty() {
        e.message(format!("{} audio files are all zero bytes (damaged copy), imported as silence", blank.len()));
    }
    Ok(missing)
}

#[cfg(test)]
mod tests {

    use super::*;
    #[test]
    fn sides_of_a_listed_stereo_file_take_a_channel_each() {
        let dir = std::env::temp_dir().join(format!("sc-ptx-sides-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entries: Vec<String> = ["Beat.wav", "Vox.L.wav"].map(String::from).to_vec();
        for f in &entries {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let pick = |stem: &str, listed| audio_for(&dir, &entries, stem, listed).map(|(_, ch)| ch);
        assert_eq!(pick("Beat.L", Some("Beat.wav")), Some(Some(0)));
        assert_eq!(pick("Beat.R", Some("Beat.wav")), Some(Some(1)));
        assert_eq!(pick("Beat.R", None), Some(Some(1)));
        assert_eq!(pick("Vox.L", Some("Vox.L.wav")), Some(None), "a split file is its side already");
        assert_eq!(pick("Beat", Some("Beat.wav")), Some(None));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn track_colors_skip_the_default_and_follow_the_track_index() {
        // Track 1 coloured 43, track 0 left on the default, index 9 past the last track.
        let block = |idx: u16, color: u16| -> Vec<u8> {
            let mut v = vec![0x5a, 1, 0];
            v.extend_from_slice(&10u32.to_le_bytes());
            v.extend_from_slice(&TRACK_DISPLAY.to_le_bytes());
            v.extend_from_slice(&idx.to_le_bytes());
            v.extend_from_slice(&1u16.to_le_bytes());
            v.extend_from_slice(&color.to_le_bytes());
            v.extend_from_slice(&[0; 4]);
            v
        };
        let b = [block(1, 43), block(0, DEFAULT_COLOR), block(9, 61)].concat();
        assert_eq!(track_colors(&Blocks::new(&b), 3), vec![None, Some(43), None]);
        assert_eq!(palette_color(43), palette_color(43));
        assert_ne!(palette_color(43), palette_color(61));
    }

    #[test]
    fn uad_2_plugins_match_their_uadx_versions() {
        let l = vec![
            ("vst3:A".to_string(), "UADx 1176 Rev A Compressor".to_string()),
            ("vst3:B".to_string(), "UADx 1176LN Rev E Compressor".to_string()),
        ];
        assert_eq!(installed_match("UAD UA 1176 Rev A", &l, true).as_deref(), Some("vst3:A"));
        assert_eq!(installed_match("UAD UA 1176LN Rev E", &l, true).as_deref(), Some("vst3:B"));
        assert_eq!(installed_match("UAD LA3A", &l, true), None);
    }

    #[test]
    fn clip_names_lead_to_their_files() {
        assert_eq!(file_stem("DT x NM - Blinds 165BPM-04.L"), "DT x NM - Blinds 165BPM.L");
        assert_eq!(file_stem("3.03_458-01"), "3.03_458");
        assert_eq!(file_stem("3.01_456"), "3.01_456");
        assert_eq!(file_stem("juice wrld vx.45"), "juice wrld vx.45");
    }

    #[test]
    fn newer_plugin_versions_match_by_name() {
        let installed = vec![
            ("vst3:A".to_string(), "SSL G-Channel Stereo".to_string()),
            ("vst3:B".to_string(), "H-Delay Stereo".to_string()),
            ("vst3:C".to_string(), "Q4 Stereo".to_string()),
        ];
        assert_eq!(installed_match("SSLGChannel", &installed, true).as_deref(), Some("vst3:A"));
        assert_eq!(installed_match("H-Delay", &installed, true).as_deref(), Some("vst3:B"));
        assert_eq!(installed_match("Q4", &installed, false).as_deref(), Some("vst3:C"));
        assert_eq!(installed_match("EQ3 1-Band", &installed, true), None);
        let both = vec![("vst3:M".to_string(), "H-Delay Mono".to_string()), ("vst3:S".to_string(), "H-Delay Stereo".to_string())];
        assert_eq!(installed_match("H-Delay", &both, true).as_deref(), Some("vst3:S"));
        assert_eq!(installed_match("H-Delay", &both, false).as_deref(), Some("vst3:M"));
        let ff = vec![
            ("vst3:Q3".to_string(), "Pro-Q 3".to_string()),
            ("vst3:Q4".to_string(), "Pro-Q 4".to_string()),
            ("vst3:L2".to_string(), "Pro-L 2".to_string()),
        ];
        assert_eq!(installed_match("FabFilter Pro-Q 2", &ff, true).as_deref(), Some("vst3:Q4"), "newest version, vendor dropped");
        assert_eq!(installed_match("FabFilter Pro-L", &ff, true).as_deref(), Some("vst3:L2"));
        assert_eq!(installed_match("FabFilter Pro-MB", &ff, true), None);
    }

    #[test]
    fn the_version_picks_how_a_session_is_read() {
        let mut head = vec![0u8; 64];
        head.extend_from_slice(b"Pro Tools HD\0\0\x0310.3.9\0Release");
        assert_eq!(pt_version(&head).as_deref(), Some("10.3.9"));
        assert_eq!(pt_version(b"no version here"), None);
    }

    /// Each version family Pro Tools writes in the header picks its profile; sessions without a
    /// version fall back to the layout they hold.
    #[test]
    fn the_version_family_picks_the_profile() {
        let header = |product: &str, version: &str| {
            let mut head = vec![0u8; 32];
            head.extend_from_slice(format!("Pro Tools {product}\0\0\x03{version}\0Release").as_bytes());
            pt_version(&head)
        };
        for (product, version, profile) in [
            ("HD", "10.3.9", Profile::Pt10),
            ("HD", "10.3.10", Profile::Pt10),
            ("Ultimate", "12.5.0", Profile::Pt12),
            ("HD", "12.5.2", Profile::Pt12),
            ("Ultimate", "12.6.0", Profile::Pt12),
        ] {
            let found = header(product, version);
            assert_eq!(found.as_deref(), Some(version));
            assert_eq!(Profile::detect(found.as_deref(), false, true), profile, "{version}");
            assert_eq!(Profile::detect(found.as_deref(), true, true), profile, "{version}: classic even with a playlist list");
        }
        assert_eq!(Profile::detect(Some("2019.6.0"), true, true), Profile::Modern);
        assert_eq!(Profile::detect(None, true, true), Profile::Modern, "no version, playlist list");
        assert_eq!(Profile::detect(None, false, true), Profile::ClassicUnknown, "no version, track list only");
        assert_eq!(Profile::detect(None, false, false), Profile::Unknown);
        assert_eq!(Profile::detect(Some("12.5.0"), false, false), Profile::Unknown, "a version but no tracks");
        assert_eq!(
            [Profile::Pt10, Profile::Pt12, Profile::ClassicUnknown, Profile::Modern].map(Profile::label),
            ["pt10", "pt12", "classic-unknown", "modern"]
        );
    }

    #[test]
    fn takes_group_by_their_base_name() {
        assert_eq!(family("VERSE.dup4.01"), "VERSE");
        assert_eq!(family("hk-2"), "hk");
        assert_eq!(family("ju hook 1.02"), "ju hook 1");
        assert_eq!(family("Lead 1.dup1.17"), "Lead 1");
        assert_eq!(family("Instrumental"), "Instrumental");
    }

    /// A block: `0x5a`, u16, u32 length (counted from the type), u16 type, payload.
    fn block(kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0x5a, 1, 0];
        v.extend_from_slice(&u32::try_from(payload.len() + 2).unwrap().to_le_bytes());
        v.extend_from_slice(&kind.to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    /// A plugin automation lane as Pro Tools writes it: breakpoints, then the parameter's name.
    fn lane(name: &str, points: &[(u32, i32)]) -> Vec<u8> {
        let mut p = vec![0x01, 0x46, 0x01, 0x00, 0, 0, 0, 0, 0, 0];
        p.extend_from_slice(&u32::try_from(points.len()).unwrap().to_le_bytes());
        p.extend_from_slice(&4u16.to_le_bytes());
        p.extend_from_slice(&[0; 6]);
        for &(at, v) in points {
            p.extend_from_slice(&at.to_le_bytes());
            p.extend_from_slice(&v.to_le_bytes());
        }
        p.extend_from_slice(&[0, 0]);
        let mut inner = block(BREAKPOINTS, &p);
        inner.extend(named(name));
        block(AUTOMATION_LANE, &inner)
    }

    #[test]
    fn plugin_automation_reads_moving_lanes_by_name() {
        let mut lanes = lane("Mix", &[(0, -(1 << 30)), (3_111_119, (1 << 30) - 1), (3_158_666, -(1 << 30))]);
        lanes.extend(lane("Feedback", &[(0, 0)]));
        let b = block(PLUGIN_AUTOMATION, &lanes);
        let got = plugin_lanes(&Blocks::new(&b), 0);
        assert_eq!(got.len(), 1, "a one-point lane is left out");
        assert_eq!(got[0].name, "Mix");
        let pts: Vec<(u64, f32)> = got[0].points.iter().map(|&(a, v)| (a, (v * 100.0).round() / 100.0)).collect();
        assert_eq!(pts, vec![(0, 0.0), (3_111_119, 1.0), (3_158_666, 0.0)]);
    }

    #[test]
    fn send_level_lane_reads_tenths_of_a_db_and_skips_flat_lanes() {
        let lane = |points: &[(u32, i16)]| {
            let mut p = vec![0x01, 0x46, 0x01, 0x00, 0, 0, 0, 0, 0, 0];
            p.extend_from_slice(&u32::try_from(points.len()).unwrap().to_le_bytes());
            p.extend_from_slice(&2u16.to_le_bytes());
            p.extend_from_slice(&[0; 6]);
            for &(at, v) in points {
                p.extend_from_slice(&at.to_le_bytes());
                p.extend_from_slice(&v.to_le_bytes());
            }
            block(MIXER_LANE, &p)
        };
        let b = lane(&[(0, -1440), (1_491_178, 37), (1_536_025, -1440)]);
        assert_eq!(level_lane(&Blocks::new(&b), 0), vec![(0, -144.0), (1_491_178, 3.7), (1_536_025, -144.0)]);
        let flat = lane(&[(0, -1440), (158_760_000, -1440)]);
        assert!(level_lane(&Blocks::new(&flat), 0).is_empty());
    }

    fn named(name: &str) -> Vec<u8> {
        let mut v = u32::try_from(name.len()).unwrap().to_le_bytes().to_vec();
        v.extend_from_slice(name.as_bytes());
        v
    }

    /// A whole path (`whole`) or one channel of the path with id `parent`.
    fn path(name: &str, channels: u16, hardware: bool, id: u8, parent: Option<u8>) -> Vec<u8> {
        let mut p = vec![2, u8::from(parent.is_none())];
        p.extend(named(name));
        p.extend_from_slice(&u32::from(channels).to_le_bytes());
        for c in 0..channels {
            p.extend_from_slice(&(c + 1).to_le_bytes());
        }
        match parent {
            None => p.extend_from_slice(&[0xff, 0xff, 1, u8::from(hardware), 0, 0, 0, 0, 0x2a, 0, 0, 0, id, 1, 2, 3, 4, 5, 6, 7]),
            Some(of) => p.extend_from_slice(&[
                0x21, 0, 1, 0, 0, 0, 0, 0, 0x2a, 0, 0, 0, id, 1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 0, 0x2a, 0, 0, 0, of, 1, 2, 3, 4, 5, 6, 7,
            ]),
        }
        p.extend(block(0x2601, &[0, 0, 0, 0]));
        block(PATH, &p)
    }

    fn mixer_path(dest: &str, tenths: i32) -> Vec<u8> {
        let mut level = vec![1];
        level.extend_from_slice(&tenths.to_le_bytes());
        level.extend_from_slice(&[0; 8]);
        let mut d = vec![0x21, 0, 1, 1];
        d.extend_from_slice(&[0; 32]);
        d.extend(named(dest));
        d.extend_from_slice(&[1, 1, 0xff, 0xff]);
        let mut m = block(LEVEL, &level);
        m.extend(block(DESTINATION, &d));
        block(MIXER_PATH, &m)
    }

    /// A track: name, inserts, an output and sends, then (after `gap` bytes) its input.
    fn track(name: &str, outs: &[(&str, i32)], input: &str, gap: usize) -> Vec<u8> {
        let mut name_block = named(name);
        name_block.extend_from_slice(&[1, 0, 1, 0]);
        let mut t = block(0x102d, &block(TRACKS, &name_block));
        t.extend_from_slice(&[0, 0, 0, 0]);
        t.extend(block(TRACK_INSERTS, &[0, 0]));
        for (dest, tenths) in outs {
            t.extend(mixer_path(dest, *tenths));
        }
        t.extend(std::iter::repeat_n(0, gap));
        t.extend_from_slice(&[1, 1, 2, 0]);
        t.extend_from_slice(&[0x10; 8]);
        t.extend_from_slice(&[0; 9]);
        t.extend(named(input));
        t.extend_from_slice(&[0; 40]);
        block(TRACK, &t)
    }

    #[test]
    fn xpitch_state_sets_realtime_group_and_settings() {
        let xml = "<XVox><PARAM id=\"paramPitchShiftMode\" value=\"High Quality\"/><PARAM id=\"paramScaleRoot\" value=\"C\"/><PARAM id=\"paramScaleType\" value=\"Chromatic\"/><PARAM id=\"paramSpeed\" value=\"0.669\"/><INSTANCEGROUP group=\"-1\"/><Scale root=\"0\" type=\"5\"/></XVox>";
        let mut comp = b"VC2!".to_vec();
        comp.extend_from_slice(&u32::try_from(xml.len()).unwrap().to_le_bytes());
        comp.extend_from_slice(xml.as_bytes());
        comp.extend_from_slice(b"tail");
        let mut template = b"SCV3".to_vec();
        template.extend_from_slice(&u32::try_from(comp.len()).unwrap().to_le_bytes());
        template.extend_from_slice(&comp);
        template.extend_from_slice(b"ctrl");
        let out = xpitch_state(&template, Some(2), Some(1), Some(0.25)).expect("patched");
        let text = String::from_utf8_lossy(&out);
        for want in ["value=\"Realtime\"", "group=\"0\"", "value=\"D\"", "value=\"Minor\"", "value=\"0.25\"", "<Scale root=\"2\" type=\"1\"/>"] {
            assert!(text.contains(want), "{want} in {text}");
        }
        assert!(out.ends_with(b"tailctrl"));
        let comp_len = usize::try_from(u32::from_le_bytes(out[4..8].try_into().unwrap())).unwrap();
        assert_eq!(out.len(), 8 + comp_len + 4);
        // Unknown key and scale leave the chromatic default.
        let plain = String::from_utf8_lossy(&xpitch_state(&template, None, None, None).unwrap()).into_owned();
        assert!(plain.contains("value=\"Chromatic\"") && plain.contains("group=\"0\""));
        assert!(xpitch_state(b"not a state", None, None, None).is_none());
    }

    #[test]
    fn xpitch_settings_read_key_scale_and_flipped_speed() {
        let at = std::collections::BTreeMap::from([("2".to_string(), 7.0), ("1".to_string(), 1.0), ("4".to_string(), 1.0)]);
        assert_eq!(xpitch_settings(&at), (Some(7), Some(1), Some(0.0)));
        assert_eq!(xpitch_settings(&std::collections::BTreeMap::new()), (None, None, None));
    }

    #[test]
    fn mixer_path_panners_are_read() {
        let mut level = vec![1u8];
        let mut words = [0i32; 37];
        words[3] = -100;
        words[10] = 40;
        for w in words {
            level.extend_from_slice(&w.to_le_bytes());
        }
        assert_eq!(mixer_pan(Bytes::le(&level)), Some((-100, 40)));
        words[1] = 1;
        let odd: Vec<u8> = std::iter::once(1u8).chain(words.iter().flat_map(|w| w.to_le_bytes())).collect();
        assert_eq!(mixer_pan(Bytes::le(&odd)), None, "unknown layout");
        assert_eq!(mixer_pan(Bytes::le(&level[..20])), None, "too short");
    }

    #[test]
    fn panners_fit_the_track() {
        assert_eq!(pan_for((-100, 0), 1), vec![-1.0]);
        assert_eq!(pan_for((100, 0), 1), vec![1.0]);
        assert_eq!(pan_for((-100, 100), 1), vec![0.0]);
        assert_eq!(pan_for((-100, 100), 2), vec![-1.0, 1.0]);
        assert_eq!(pan_for((-50, 50), 2), vec![-0.5, 0.5]);
    }

    #[test]
    fn busses_and_outputs_come_from_the_bus_list() {
        let mut list = path("A 1-2", 2, true, 1, None);
        list.extend(path("A 1", 1, false, 2, Some(1)));
        list.extend(path("Verb", 2, false, 3, None));
        list.extend(path("Verb.L", 1, false, 4, Some(3)));
        list.extend(path("VoxKey", 1, false, 5, Some(9)));
        let mut b = vec![0u8; 16];
        b.extend(block(BUS_LIST, &list));
        let got: Vec<(String, usize, bool)> = bus_paths(&Blocks::new(&b)).into_iter().map(|p| (p.name, p.channels, p.hardware)).collect();
        assert_eq!(
            got,
            [("A 1-2", 2, true), ("A 1", 1, true), ("Verb", 2, false), ("Verb.L", 1, false), ("VoxKey", 1, false)]
                .map(|(n, c, h)| (n.to_string(), c, h))
                .to_vec()
        );
    }

    #[test]
    fn a_track_names_its_output_sends_and_input() {
        let mut b = vec![0u8; 16];
        b.extend(track("Vox", &[("Bus 3-4", -73), ("Verb", -263), ("Delay", -1440)], "Input 2", 0));
        b.extend(track("Verb", &[("A 1-2", 0)], "Verb", 2));
        b.extend(block(TRACK, &block(0x102d, &[0; 4])));
        let d = Blocks::new(&b);
        let routes = track_routes(&d, &tracks::mixer_tracks(&d).into_iter().map(Some).collect::<Vec<_>>());
        assert_eq!(routes.len(), 2, "blocks without an insert container aren't tracks");
        assert_eq!(routes[0].output.as_deref(), Some("Bus 3-4"));
        assert_eq!(routes[0].sends, vec![("Verb".to_string(), -26.3), ("Delay".to_string(), -144.0)]);
        assert_eq!(routes[0].input.as_deref(), Some("Input 2"));
        assert_eq!(routes[1].output.as_deref(), Some("A 1-2"));
        assert!(routes[1].sends.is_empty());
        assert_eq!(routes[1].input.as_deref(), Some("Verb"), "two bytes more before the input");
    }

    /// A Pro Tools 12 session (no playlist list) whose tracks aren't named after their playlists:
    /// the header's track list says what each plays (SONG4.ptx: track `Audio 5.dup1` plays `HK LD1`).
    #[test]
    fn older_sessions_take_each_tracks_playlist_from_the_header() {
        let header_track = |kind: u8, playlist: &str| {
            let mut p = vec![kind, 0];
            p.extend(named(playlist));
            p.extend_from_slice(&[0, 0, 0, 0, 0, 0x2a, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
            block(HEADER_TRACK, &p)
        };
        let mut b = b"\0\0Pro Tools 12.5.0\0".to_vec();
        let mut list = header_track(0, "HK LD1");
        list.extend(header_track(2, "Verb"));
        b.extend(block(0x2519, &[list.clone(), list].concat()));
        let tracks = [track("Audio 5.dup1", &[("Bus 1-2", 0)], "", 0), track("Verb", &[("A 1-2", 0)], "Bus 1-2", 0)].concat();
        let ptx = parse(&[b, tracks.clone()].concat());
        assert_eq!(ptx.profile, Profile::Pt12);
        assert_eq!(ptx.active, ["HK LD1", "Verb"]);
        assert_eq!(ptx.kinds, [0, 2]);
        let bare = parse(&[b"\0\0Pro Tools 12.5.0\0".to_vec(), tracks].concat());
        assert_eq!(bare.active, ["Audio 5.dup1", "Verb"], "no header list: tracks are named after their playlists");
    }

    #[test]
    fn routes_become_busses_and_the_main_output() {
        let paths = [("A 1-2", 2, true), ("Out 3-4", 2, true), ("Verb", 2, false), ("bus 1", 1, false), ("Bus 1", 1, false)]
            .map(|(n, c, h)| PtxPath { name: n.to_string(), channels: c, hardware: h });
        let mut s = Session::default();
        let mut busses = HashMap::new();
        let mut to = |s: &mut Session, n: &str, main: Option<&str>| path_route(s, &paths, main, &mut busses, n);
        assert_eq!(to(&mut s, "A 1-2", Some("A 1-2")), Some(Route::Main));
        let out = to(&mut s, "Out 3-4", Some("A 1-2"));
        assert!(matches!(out, Some(Route::Bus(_))), "an output bus other than the master's is a bus, not silent hardware");
        assert_eq!(to(&mut s, "Out 3-4", Some("A 1-2")), out);
        assert_eq!(to(&mut s, "Out 3-4", None), Some(Route::Main), "no master fader: every output bus is heard");
        assert_eq!(to(&mut s, "Input 1", None), None);
        let verb = to(&mut s, "Verb", None);
        assert_eq!(to(&mut s, "Verb", None), verb);
        let (a, b) = (to(&mut s, "bus 1", None), to(&mut s, "Bus 1", None));
        assert_ne!(a, b, "busses whose names differ only in case stay apart");
        assert_eq!(s.busses.len(), 4);
        assert_eq!(s.bus_by_name("bus 1").map(|x| x.format), Some(ChannelFormat::Mono));
    }

    fn header_track(kind: u8, playlist: &str) -> Vec<u8> {
        let mut p = vec![kind, 0];
        p.extend(named(playlist));
        p.extend_from_slice(&[0, 0, 0, 0, 0, 0x2a, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
        block(HEADER_TRACK, &p)
    }

    /// The header's track list (Pro Tools writes it twice).
    fn header_list(entries: &[(u8, &str)]) -> Vec<u8> {
        let list: Vec<u8> = entries.iter().flat_map(|(k, n)| header_track(*k, n)).collect();
        block(0x2519, &[list.clone(), list].concat())
    }

    /// A modern playlist-list entry: three bytes, the track type, the playlist name.
    fn listed(kind: u8, playlist: &str) -> Vec<u8> {
        let mut p = vec![0, 0, 0, kind];
        p.extend(named(playlist));
        block(ACTIVE, &p)
    }

    fn two_tracks() -> Vec<u8> {
        [track("Audio 5.dup1", &[("Bus 1-2", -60)], "Input 1", 0), track("Verb", &[("A 1-2", 0)], "Bus 1-2", 0)].concat()
    }

    fn session(version: Option<&str>, parts: &[Vec<u8>]) -> Ptx {
        let mut b = vec![0u8; 16];
        if let Some(v) = version {
            b.extend_from_slice(format!("Pro Tools HD\0\0\x03{v}\0Release\0").as_bytes());
        }
        b.extend(parts.concat());
        parse(&b)
    }

    fn check_routes(ptx: &Ptx) {
        assert_eq!(ptx.routes.len(), 2);
        assert_eq!(ptx.routes[0].output.as_deref(), Some("Bus 1-2"));
        assert_eq!(ptx.routes[0].input.as_deref(), Some("Input 1"));
        assert_eq!(ptx.routes[1].output.as_deref(), Some("A 1-2"));
    }

    #[test]
    fn a_pt10_session_reads_the_header_track_list() {
        let ptx = session(Some("10.3.9"), &[header_list(&[(0, "HK LD1"), (2, "Verb")]), two_tracks()]);
        assert_eq!(ptx.profile, Profile::Pt10);
        assert_eq!(ptx.active, ["HK LD1", "Verb"]);
        assert_eq!(ptx.kinds, [0, 2]);
        check_routes(&ptx);
    }

    #[test]
    fn a_pt12_session_reads_the_header_track_list_not_a_playlist_list() {
        let ptx = session(Some("12.5.2"), &[listed(0, "Stray"), header_list(&[(0, "HK LD1"), (2, "Verb")]), two_tracks()]);
        assert_eq!(ptx.profile, Profile::Pt12);
        assert_eq!(ptx.active, ["HK LD1", "Verb"]);
        assert_eq!(ptx.kinds, [0, 2]);
        check_routes(&ptx);
    }

    /// A classic session with no version whose header list is short: the track names are used.
    #[test]
    fn a_classic_session_without_a_version_falls_back_to_track_names() {
        let ptx = session(None, &[block(0x2519, &header_track(0, "HK LD1")), two_tracks()]);
        assert_eq!(ptx.profile, Profile::ClassicUnknown);
        assert_eq!(ptx.active, ["Audio 5.dup1", "Verb"]);
        assert!(ptx.profile.adds_best_takes());
        check_routes(&ptx);
    }

    #[test]
    fn a_modern_session_reads_its_playlist_list() {
        let ptx = session(None, &[listed(0, "HK LD1.03"), listed(2, "Verb"), header_list(&[(0, "Other"), (2, "Verb")]), two_tracks()]);
        assert_eq!(ptx.profile, Profile::Modern);
        assert_eq!(ptx.active, ["HK LD1.03", "Verb"]);
        assert_eq!(ptx.kinds, [0, 2]);
        assert!(!ptx.profile.adds_best_takes(), "modern sessions list exactly what plays");
        check_routes(&ptx);
    }

    #[test]
    fn a_session_with_neither_layout_lists_no_tracks() {
        let ptx = session(Some("12.5.0"), &[header_list(&[(0, "HK LD1")])]);
        assert_eq!(ptx.profile, Profile::Unknown);
        assert!(ptx.active.is_empty() && ptx.routes.is_empty());
    }

    /// A track sent to an output bus other than the master's feeds a bus named after it, and a
    /// track taking that path as its input listens to that bus (a print track).
    #[test]
    fn a_hardware_output_feeds_the_track_that_takes_it_as_input() {
        let paths = [("A 1-2", 2, true), ("Out 3-4", 2, true)].map(|(n, c, h)| PtxPath { name: n.to_string(), channels: c, hardware: h }).to_vec();
        let route = |input: Option<&str>, output: &str| PtxRoute {
            input: input.map(str::to_string),
            output: Some(output.to_string()),
            fader_db: None,
            pan: None,
            ..Default::default()
        };
        let ptx = Ptx {
            active: ["Beat", "Print", "Master 1"].map(str::to_string).to_vec(),
            kinds: vec![0, 0, 5],
            routes: vec![route(None, "Out 3-4"), route(Some("Out 3-4"), "A 1-2"), route(None, "A 1-2")],
            paths,
            ..Ptx::default()
        };
        let mut s = Session::default();
        let mut tracks = HashMap::new();
        for name in ["Beat", "Print"] {
            tracks.insert(name.to_string(), (s.add_track(TrackKind::Audio, ChannelFormat::Mono, Some(name)), name.to_string()));
        }
        place_routes(&mut s, &ptx, &tracks, 0);
        let bus = s.bus_by_name("Out 3-4").map(|b| b.id);
        assert!(bus.is_some(), "a bus named after the output path");
        let mixer = |n: &str| tracks.get(n).and_then(|(id, _)| s.track(*id)).map(|t| (t.mixer.input.clone(), t.mixer.output.clone()));
        let (_, beat_out) = mixer("Beat").unwrap_or_default();
        let (print_in, print_out) = mixer("Print").unwrap_or_default();
        assert_eq!(Some(beat_out), bus.map(Route::Bus));
        assert_eq!(Some(print_in), bus.map(Route::Bus));
        assert_eq!(print_out, Route::Main, "the master fader's output stays the main output");
    }

    /// Reads a real session when `SOUNDCRAFT_PTX_SAMPLE` names one (skipped otherwise): every
    /// listed track gets a routing entry, and outputs name paths in the bus list.
    #[test]
    fn a_sample_session_routes_its_tracks() {
        let Ok(file) = std::env::var("SOUNDCRAFT_PTX_SAMPLE") else { return };
        let Ok(raw) = std::fs::read(&file) else { return };
        let ptx = parse(&decode(&raw));
        assert!(!ptx.paths.is_empty(), "{file}: no bus list");
        assert_eq!(ptx.routes.len(), ptx.active.len(), "{file}: one route per track");
        for r in &ptx.routes {
            if let Some(o) = &r.output {
                assert!(ptx.paths.iter().any(|p| &p.name == o), "{file}: output {o} not in the bus list");
            }
        }
    }

    /// Clips index the session's file list (the u32 after each definition); folder names in the
    /// list, which have no file type after them, are not files.
    #[test]
    fn clips_index_the_file_list() {
        let mut list = named("Audio Files");
        list.extend_from_slice(&[0, 0, 0, 0]);
        for f in ["Beat.L.wav", " Vox.191_464.wav"] {
            list.extend(named(f));
            list.extend_from_slice(b"EVAW");
        }
        list.extend(named("Drive"));
        let mut def = named("Vox.191_464-01");
        def.extend_from_slice(&[0, 0x10, 0x10, 0, 0, 5, 9]);
        let mut b = block(media::FILE_LIST, &list);
        b.extend(block(CLIP_DEF, &def));
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&[0; 16]);
        let ptx = parse(&b);
        assert_eq!(ptx.files, ["Beat.L.wav", " Vox.191_464.wav"]);
        assert_eq!(ptx.clips, [PtxClip { name: "Vox.191_464-01".into(), offset: 5, length: 9, file: Some(1) }]);
    }

    /// A clip whose stem names no file falls back on the session's own file name for it, matched
    /// loosely (copies lose leading spaces and turn spaces to underscores), then on the take tag
    /// of a track renamed since recording; ambiguous matches load nothing.
    #[test]
    fn renamed_takes_find_their_files() {
        let dir = std::env::temp_dir().join(format!("soundcraft-ptx-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = [
            "Beat.L.wav",
            "Juice_REC.01_162.wav",
            "Juice_REC_162.wav",
            "fghfd.391_1893.wav",
            "Rec.331_1754.wav",
            "A.1_7.wav",
            "B.1_7.wav",
            "notes.txt",
        ];
        for f in files {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let entries: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        let found = |stem: &str, listed: Option<&str>| {
            find_audio(&dir, &entries, stem, listed).and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        };
        assert_eq!(found("Beat.L", Some("Other.wav")).as_deref(), Some("Beat.L.wav"), "the stem comes first");
        assert_eq!(found("Juice REC.01_162", None).as_deref(), Some("Juice_REC.01_162.wav"));
        assert_eq!(found(" fghfd.391_1893", Some(" fghfd.391_1893.wav")).as_deref(), Some("fghfd.391_1893.wav"));
        assert_eq!(found("Vox 3.01", Some(" fghfd.331_1754.wav")).as_deref(), Some("Rec.331_1754.wav"), "track renamed");
        assert_eq!(found("C.1_7", None), None, "two files end in .1_7");
        assert_eq!(found("notes", None), None, "not audio");
        assert_eq!(found("Gone", Some("Gone.wav")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The tempo ruler: one event per (Pro Tools ticks from bar 1, BPM, ticks per beat, sample
    /// position of the first event), then the sample rate.
    fn tempo_ruler(events: &[(u64, f64, u32)], song_start: Option<u64>) -> Vec<u8> {
        let mut p = b"Tempo".to_vec();
        p.extend_from_slice(&2u16.to_le_bytes());
        p.extend_from_slice(&u32::try_from(events.len() * 57 + 8).unwrap().to_le_bytes());
        p.extend_from_slice(&u32::try_from(events.len()).unwrap().to_le_bytes());
        p.extend_from_slice(&[0; 4]);
        for (i, &(tick, bpm, beat)) in events.iter().enumerate() {
            let anchor = song_start.filter(|_| i == 0);
            p.extend_from_slice(b"Const");
            p.extend_from_slice(&1u16.to_le_bytes());
            p.extend_from_slice(&46u32.to_le_bytes());
            p.extend_from_slice(b"TMS");
            p.extend_from_slice(&1u16.to_le_bytes());
            p.extend_from_slice(&20u32.to_le_bytes());
            p.extend_from_slice(&[0, u8::from(anchor.is_some())]);
            p.extend_from_slice(&anchor.unwrap_or(0).to_le_bytes());
            p.extend_from_slice(&(PT_TICK_ZERO + tick).to_le_bytes());
            p.extend_from_slice(&[0, u8::from(i == 0)]);
            p.extend_from_slice(&bpm.to_le_bytes());
            p.extend_from_slice(&beat.to_le_bytes());
            p.extend_from_slice(&[0; 5]);
        }
        p.extend_from_slice(&48000f64.to_le_bytes());
        block(TEMPO, &p)
    }

    /// Pro Tools 12 and later: the ruler inside its track, then the manual tempo and the switch;
    /// a second copy of the ruler follows on its own.
    fn ruler_track(ruler: Vec<u8>, manual: f64, conductor: bool) -> Vec<u8> {
        let mut p = named("Tempo");
        p.extend(ruler.clone());
        p.extend_from_slice(&manual.to_le_bytes());
        p.extend_from_slice(&[u8::from(conductor), 5, 0]);
        [block(TEMPO_RULER, &p), ruler].concat()
    }

    /// Pro Tools 10: the switch in the transport settings, the manual tempo in the click settings.
    fn pt10_settings(manual: f64, conductor: bool) -> Vec<u8> {
        let mut transport = vec![0u8; 61];
        transport[44] = u8::from(conductor);
        transport[54..58].copy_from_slice(&960_000u32.to_le_bytes());
        let mut click = vec![0x3c, 0, 0x64, 0, 0x64, 0, 0x3c, 0, 0x7f, 0, 0x64, 0, 2, 0, 1, 1, 1, 1, 0, 0, 1];
        click.extend_from_slice(&manual.to_le_bytes());
        [block(TRANSPORT, &transport), block(CLICK, &click)].concat()
    }

    fn meter(n: u32, d: u32) -> Vec<u8> {
        let mut p = b"Meter".to_vec();
        p.extend_from_slice(&2u16.to_le_bytes());
        p.extend_from_slice(&64u32.to_le_bytes());
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(&PT_TICK_ZERO.to_le_bytes());
        for v in [1, n, d] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        p.extend_from_slice(&[0; 28]);
        p.extend_from_slice(&PT_TICK_ZERO.to_le_bytes());
        block(METER, &p)
    }

    const QUARTER: u32 = 960_000;

    /// With the conductor on, the ruler plays: its changes land at the same beat (Pro Tools'
    /// 960000 ticks per quarter become 960), and a tempo counted in eighths becomes quarters.
    #[test]
    fn a_modern_session_with_the_conductor_on_plays_its_tempo_ruler() {
        let ruler =
            tempo_ruler(&[(0, 193.0, QUARTER), (96 * u64::from(QUARTER), 170.0, QUARTER), (100 * u64::from(QUARTER), 140.0, QUARTER / 2)], None);
        let ptx = session(None, &[ruler_track(ruler, 120.0, true), pt10_settings(99.0, false), listed(0, "Beat"), two_tracks()]);
        assert_eq!(ptx.profile, Profile::Modern);
        assert_eq!(ptx.tempo.conductor, Some(true), "the switch after the ruler wins over the transport's");
        assert_eq!(ptx.tempo.manual, Some(120.0));
        assert_eq!(ptx.tempo.plays(), [(0, 193.0), (96 * 960, 170.0), (100 * 960, 70.0)]);
        let mut s = Session::default();
        assert_eq!(apply_tempo(&mut s, &ptx.tempo, 0), "tempo 193 BPM (tempo ruler, 2 tempo changes)");
        assert_eq!(s.tempo.tempo_at_tick(96 * 960), 170.0);
    }

    /// With the conductor off, the manual tempo plays and the ruler (often left at 120) doesn't.
    #[test]
    fn a_pt12_session_with_the_conductor_off_plays_its_manual_tempo() {
        let ptx = session(
            Some("12.5.2"),
            &[ruler_track(tempo_ruler(&[(0, 120.0, QUARTER)], None), 150.0, false), header_list(&[(0, "HK LD1"), (2, "Verb")]), two_tracks()],
        );
        assert_eq!(ptx.profile, Profile::Pt12);
        assert_eq!(ptx.tempo.bpm(), Some(150.0));
        let mut s = Session::default();
        assert_eq!(apply_tempo(&mut s, &ptx.tempo, 0), "tempo 150 BPM (manual tempo)");
        assert_eq!(s.tempo.tempos().len(), 1);
        assert_eq!(s.tempo.tempo_at_tick(0), 150.0);
    }

    /// Pro Tools 10 has no ruler track: the switch and the manual tempo come from the transport
    /// and click settings; the ruler's first event says where bar 1 sits.
    #[test]
    fn a_pt10_session_reads_its_tempo_from_the_transport_and_click_settings() {
        let parts = |conductor| {
            vec![
                tempo_ruler(&[(0, 81.484, QUARTER), (16 * u64::from(QUARTER), 120.0, QUARTER)], Some(566_102)),
                meter(3, 4),
                pt10_settings(163.0, conductor),
                header_list(&[(0, "HK LD1"), (2, "Verb")]),
                two_tracks(),
            ]
        };
        let off = session(Some("10.3.9"), &parts(false));
        assert_eq!(off.profile, Profile::Pt10);
        assert_eq!((off.tempo.conductor, off.tempo.manual, off.tempo.song_start), (Some(false), Some(163.0), Some(566_102)));
        assert_eq!(off.tempo.plays(), [(0, 163.0)]);
        let on = session(Some("10.3.9"), &parts(true));
        assert_eq!(on.tempo.plays(), [(0, 81.484), (16 * 960, 120.0)]);
        assert_eq!(on.tempo.meter, Some((3, 4)));
        let mut s = Session::default();
        let note = apply_tempo(&mut s, &on.tempo, 0);
        assert_eq!(note, "tempo 81.484 BPM (tempo ruler, 1 tempo changes); bar 1 at sample 566102 as in Pro Tools");
        assert_eq!(s.tempo.origin(), 566_102);
        assert_eq!((s.tempo.meters()[0].numerator, s.tempo.meters()[0].denominator), (3, 4));
    }

    /// A song start puts bar 1 where Pro Tools has it: clips keep their Pro Tools sample positions
    /// and land on the bar and beat Pro Tools shows (s37: 163 BPM, 4/4, song start 566102).
    #[test]
    fn a_song_start_puts_bar_one_where_pro_tools_has_it() {
        use soundcraft_time::BarBeat;
        let parts = |song_start| {
            vec![
                tempo_ruler(&[(0, 120.0, QUARTER)], song_start),
                meter(4, 4),
                pt10_settings(163.0, false),
                header_list(&[(0, "HK LD1"), (2, "Verb")]),
                two_tracks(),
            ]
        };
        let ptx = session(Some("10.3.9"), &parts(Some(566_102)));
        assert_eq!(ptx.tempo.song_start, Some(566_102));
        let sr = SampleRate::HZ_48000;
        let mut s = Session { sample_rate: sr, ..Session::default() };
        assert_eq!(timeline_shift(0, sr), 0);
        assert_eq!(apply_tempo(&mut s, &ptx.tempo, 0), "tempo 163 BPM (manual tempo); bar 1 at sample 566102 as in Pro Tools");
        let bb = |bar, beat, tick| BarBeat { bar, beat, tick };
        assert_eq!(s.tempo.bar_beat_at(566_102, sr), bb(1, 1, 0));
        // A bar of 4/4 at 163 BPM is 4 * 60 / 163 s = 70674.85 samples.
        assert_eq!(s.tempo.bar_beat_at(566_102 + 70_675, sr), bb(2, 1, 0));
        assert_eq!(s.tempo.samples_at_bar_beat(bb(9, 1, 0), sr), 566_102 + 565_399);
        // A clip at sample 0 is 11.794 s = 32.04 beats before bar 1: 8 bars and 0.04 beat back,
        // in the ninth bar before bar 1 (bars before 1 count 0, -1, ...).
        assert_eq!(s.tempo.bar_beat_at(0, sr), bb(-8, 4, 922));
        // Without a song start (or at 0) the map is the old one, bar 1 at sample 0.
        for start in [None, Some(0)] {
            let mut plain = Session { sample_rate: sr, ..Session::default() };
            assert_eq!(apply_tempo(&mut plain, &session(Some("10.3.9"), &parts(start)).tempo, 0), "tempo 163 BPM (manual tempo)");
            assert_eq!((plain.tempo.origin(), plain.tempo.bar_beat_at(0, sr)), (0, bb(1, 1, 0)));
        }
        // A session at the 1-hour mark: clips and the song start move back by the same hour.
        let hour = 48_000 * 3600;
        assert_eq!(timeline_shift(hour + 5, sr), hour);
        let late = session(Some("10.3.9"), &parts(Some(hour + 566_102)));
        let mut s = Session { sample_rate: sr, ..Session::default() };
        apply_tempo(&mut s, &late.tempo, hour);
        assert_eq!(s.tempo.origin(), 566_102);
        // A song start before the shift leaves bar 1 at the start.
        let mut s = Session { sample_rate: sr, ..Session::default() };
        assert!(apply_tempo(&mut s, &ptx.tempo, hour).ends_with("before the session start, here it starts the timeline"));
        assert_eq!(s.tempo.origin(), 0);
    }

    /// A session with no tempo blocks (or a manual tempo it doesn't write) keeps the default.
    #[test]
    fn a_session_without_a_tempo_keeps_the_default() {
        let none = session(Some("12.5.0"), &[header_list(&[(0, "HK LD1"), (2, "Verb")]), two_tracks()]);
        assert_eq!(none.tempo, PtxTempo::default());
        assert_eq!(none.tempo.bpm(), None);
        let unwritten = PtxTempo { ruler: vec![(0, 140.0)], conductor: Some(false), ..PtxTempo::default() };
        assert!(unwritten.plays().is_empty(), "the ruler doesn't play when the conductor is off");
        let mut s = Session::default();
        assert_eq!(apply_tempo(&mut s, &none.tempo, 0), "no tempo in the file (kept 120 BPM)");
        assert_eq!(s.tempo, soundcraft_time::TempoMap::default());
    }

    /// Reads real sessions when `SOUNDCRAFT_PTX_TEMPO` lists them (skipped otherwise), as
    /// `bpm=path` entries separated by `|`: each session's tempo at bar 1 is the one given.
    #[test]
    fn sample_sessions_read_their_tempo() {
        let Ok(list) = std::env::var("SOUNDCRAFT_PTX_TEMPO") else { return };
        for entry in list.split('|').filter(|e| !e.trim().is_empty()) {
            let Some((bpm, file)) = entry.split_once('=') else { panic!("{entry}: not bpm=path") };
            let Ok(raw) = std::fs::read(file.trim()) else { continue };
            let ptx = parse(&decode(&raw));
            let want: f64 = bpm.trim().parse().unwrap();
            let got = ptx.tempo.bpm().unwrap_or(f64::NAN);
            assert!((got - want).abs() < 0.001, "{file}: tempo {got}, expected {want} ({:?})", ptx.tempo);
        }
    }

    #[test]
    fn a_version_never_seen_is_warned_about() {
        let mut seen = block(PLACEMENT, &[0; 32]);
        seen[1] = 8;
        assert!(parse(&seen).warnings.is_empty());
        seen[1] = 99;
        let ptx = parse(&seen);
        assert_eq!(ptx.warnings, ["clip placements (block 0x104f) in version 99, not seen before: check them"]);
        assert_eq!(ptx.versions.get(&PLACEMENT), Some(&BTreeSet::from([99])));
    }

    #[test]
    fn a_file_that_is_no_session_is_refused_with_the_reason() {
        let dir = std::env::temp_dir().join(format!("sc-ptx-refuse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut ptf = vec![3u8];
        ptf.extend_from_slice(b"0010111100101011");
        ptf.extend_from_slice(&[1, 1, 0x10, 0x1a, 0x10, 0xe1]);
        for (name, bytes, want) in [("a.ptx", b"RIFF....".to_vec(), "not a ptx session"), ("b.ptf", ptf, "scrambling type 1, big-endian")] {
            let file = dir.join(name);
            std::fs::write(&file, bytes).unwrap();
            let mut e = Engine::new(Session::default());
            let err = crate::io::open_session(&mut e, &file.to_string_lossy()).unwrap_err().to_string();
            assert!(err.contains(want), "{err}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_xor_steps_per_4096_byte_block() {
        let plain: Vec<u8> = (0..3 * PLAIN).map(|i| if i % 97 == 0 { 7 } else { 0 }).collect();
        let step = 0xef_u8;
        let raw: Vec<u8> = plain.iter().enumerate().map(|(i, &x)| if i < PLAIN { x } else { x ^ ((i >> 12) as u8).wrapping_mul(step) }).collect();
        assert_eq!(decode(&raw), plain);
    }
}
