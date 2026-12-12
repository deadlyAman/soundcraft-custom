//! Zipped sessions: opening a `.zip` that holds a `.scraft` or `.ptx` session, and File ›
//! Save Session As › Zip Session. Both work in the data folder's `Temp`, on a worker thread.
//! Saving a session that came out of a zip writes the unpacked copy, then updates the zip in
//! place: only files that changed are compressed again ([`update_zip`]).
//! `<unpacked folder>.zipfrom`, beside the folder, holds the zip's path, then what is known to
//! match it ([`Manifest`]).
//! 7-Zip is used when installed (best Deflate settings; methods the built-in reader lacks).

use crate::SoundApp;
use crate::theme::bold;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

/// Archives are untrusted: the most files and unpacked bytes one may hold.
const MAX_ENTRIES: usize = 200_000;
const MAX_BYTES: u64 = 200 << 30;

/// The zip work in progress.
pub enum ZipJob {
    /// The archive holds several sessions: ask which one.
    Pick { zip: PathBuf, sessions: Vec<String> },
    /// Unpacking; ends with the session file to open.
    Extracting(JoinHandle<Result<PathBuf, String>>),
    /// Writing a zipped session; ends with the archive.
    Saving(JoinHandle<Result<PathBuf, String>>),
}

pub fn is_zip(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|x| x.eq_ignore_ascii_case("zip"))
}

/// The session files among `names`, leaving out macOS metadata, and backup copies unless
/// there is nothing else.
fn session_entries(names: impl Iterator<Item = String>) -> Vec<String> {
    let (mut main, mut backups) = (Vec::new(), Vec::new());
    for n in names {
        let lower = n.to_ascii_lowercase().replace('\\', "/");
        let file = lower.rsplit('/').next().unwrap_or_default();
        if !(file.ends_with(".scraft") || file.ends_with(".ptx")) || file.starts_with("._") || lower.contains("__macosx/") {
            continue;
        }
        if lower.contains("session file backups/") || lower.starts_with("backups/") || lower.contains("/backups/") {
            backups.push(n)
        } else {
            main.push(n)
        }
    }
    let mut out = if main.is_empty() { backups } else { main };
    out.sort();
    out
}

fn open_archive(zip: &Path) -> Result<ZipArchive<File>, String> {
    let file = File::open(zip).map_err(|e| format!("{}: {e}", zip.display()))?;
    ZipArchive::new(file).map_err(|e| format!("{}: {e}", zip.display()))
}

/// The data folder's `Temp` (the system temporary folder without a data folder).
fn temp_dir(app: &SoundApp) -> PathBuf {
    app.data_dirs.as_ref().map_or_else(|| std::env::temp_dir().join("SoundCraft"), |d| d.temp.clone())
}

/// A new folder `<parent>/<name>`, `<name> 2`, …: nothing unpacked earlier is ever overwritten.
fn new_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    for k in 1..10_000 {
        let dir = parent.join(if k == 1 { name.to_string() } else { format!("{name} {k}") });
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    Err(format!("{}: no free folder name for {name}", parent.display()))
}

/// Marks an unpacked folder (a file beside it, so it is never zipped).
const ORIGIN_EXT: &str = "zipfrom";

fn marker(dir: &Path) -> PathBuf {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(ORIGIN_EXT);
    dir.with_file_name(name)
}

/// The unpacked folder `path` is in and the zip it came from, if it came from one.
pub fn origin(path: &Path) -> Option<(PathBuf, PathBuf)> {
    path.ancestors().find_map(|dir| {
        dir.file_name()?;
        let text = std::fs::read_to_string(marker(dir)).ok()?;
        let zip = text.lines().next().filter(|l| !l.is_empty())?;
        Some((dir.to_path_buf(), PathBuf::from(zip)))
    })
}

/// What is known to match the zip, so a save need not read unchanged files: the zip's own
/// length and time when it was last read or written, and for each file (by `/` path in the
/// folder) its size and time when it was last found equal to its entry.
#[derive(Default)]
struct Manifest {
    zip: (u64, u128),
    files: HashMap<String, (u64, u128)>,
}

/// A file's modification time, in nanoseconds since 1970 (0 when unknown).
fn stamp(meta: &std::fs::Metadata) -> u128 {
    meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
}

fn read_manifest(dir: &Path) -> Manifest {
    let mut m = Manifest::default();
    let Ok(text) = std::fs::read_to_string(marker(dir)) else { return m };
    for line in text.lines().skip(1) {
        let mut f = line.splitn(3, '\t');
        let (Some(a), Some(b), Some(c)) = (f.next(), f.next(), f.next()) else { continue };
        if a == "zip" {
            m.zip = (b.parse().unwrap_or(0), c.parse().unwrap_or(0));
        } else if let (Ok(size), Ok(time)) = (a.parse(), b.parse()) {
            m.files.insert(c.to_string(), (size, time));
        }
    }
    m
}

/// Writes the marker of `dir`: the zip's path, then the zip's length and time as they are now
/// and `files` (see [`Manifest`]).
fn write_marker(dir: &Path, zip: &Path, files: &HashMap<String, (u64, u128)>) -> Result<(), String> {
    let mut text = zip.to_string_lossy().into_owned();
    if let Ok(meta) = std::fs::metadata(zip) {
        text.push_str(&format!("\nzip\t{}\t{}", meta.len(), stamp(&meta)));
    }
    for (rel, (size, time)) in files {
        if !rel.contains(['\n', '\r']) {
            text.push_str(&format!("\n{size}\t{time}\t{rel}"));
        }
    }
    std::fs::write(marker(dir), text).map_err(|e| format!("{}: {e}", marker(dir).display()))
}

/// A file or folder in an unpacked folder.
struct Found {
    /// Its path in the folder with `/` between names: its entry's name.
    rel: String,
    path: PathBuf,
    dir: bool,
    size: u64,
    time: u128,
}

/// Everything in `dir`, as [`compress`] zips it.
fn walk(dir: &Path) -> Result<Vec<Found>, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", dir.display());
    let mut out = Vec::new();
    let mut dirs = vec![String::new()];
    while let Some(sub) = dirs.pop() {
        for entry in std::fs::read_dir(dir.join(&sub)).map_err(|e| err(&e))? {
            let entry = entry.map_err(|e| err(&e))?;
            let path = entry.path();
            let meta = std::fs::metadata(&path).map_err(|e| err(&e))?;
            let rel = format!("{sub}{}", entry.file_name().to_string_lossy());
            if meta.is_dir() {
                dirs.push(format!("{rel}/"));
            }
            out.push(Found { rel, path, dir: meta.is_dir(), size: meta.len(), time: stamp(&meta) });
        }
    }
    Ok(out)
}

/// An entry's unpacked path in the `/` form of [`Found::rel`].
fn rel_of(name: &Path) -> String {
    let parts: Vec<_> = name
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy()),
            _ => None,
        })
        .collect();
    parts.join("/")
}

/// Records, after unpacking `zip` into `dir`, which files match their entries.
fn remember_unpacked(dir: &Path, zip: &Path) -> Result<(), String> {
    let mut a = open_archive(zip)?;
    let mut sizes = HashMap::new();
    for i in 0..a.len() {
        if let Ok(f) = a.by_index_raw(i)
            && let Some(name) = f.enclosed_name()
        {
            sizes.insert(rel_of(&name), f.size());
        }
    }
    drop(a);
    let files = walk(dir)?.into_iter().filter(|f| !f.dir && sizes.get(&f.rel) == Some(&f.size)).map(|f| (f.rel, (f.size, f.time))).collect();
    write_marker(dir, zip, &files)
}

fn crc_of(path: &Path) -> io::Result<u32> {
    let mut f = File::open(path)?;
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match f.read(&mut buf)? {
            0 => return Ok(h.finalize()),
            n => h.update(buf.get(..n).unwrap_or_default()),
        }
    }
}

fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn read_at(f: &File, pos: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut f = f;
    f.seek(SeekFrom::Start(pos))?;
    let mut b = vec![0u8; len];
    f.read_exact(&mut b)?;
    Ok(b)
}

/// The central directory record at `pos`, as it is.
fn central_record(f: &File, pos: u64) -> Result<Vec<u8>, String> {
    let head = read_at(f, pos, 46).map_err(|e| e.to_string())?;
    let (Some(sig), Some(n), Some(x), Some(c)) = (head.get(..4), le16(&head, 28), le16(&head, 30), le16(&head, 32)) else {
        return Err("short central directory record".into());
    };
    if sig != 0x0201_4b50u32.to_le_bytes() {
        return Err("bad central directory record".into());
    }
    read_at(f, pos, 46 + usize::from(n) + usize::from(x) + usize::from(c)).map_err(|e| e.to_string())
}

/// `record` (a central directory record) for an entry whose local header is at `offset`, with
/// a ZIP64 field holding whichever of its sizes and offset do not fit 32 bits.
fn relocated(record: &[u8], size: u64, csize: u64, offset: u64) -> Option<Vec<u8>> {
    let (n, x, c) = (usize::from(le16(record, 28)?), usize::from(le16(record, 30)?), usize::from(le16(record, 32)?));
    let name = record.get(46..46 + n)?;
    let extra = record.get(46 + n..46 + n + x)?;
    let comment = record.get(46 + n + x..46 + n + x + c)?;
    let mut ex = Vec::with_capacity(extra.len() + 28);
    let mut i = 0;
    while let (Some(id), Some(len)) = (le16(extra, i), le16(extra, i + 2)) {
        let end = i + 4 + usize::from(len);
        if id != 1 {
            ex.extend_from_slice(extra.get(i..end)?);
        }
        i = end;
    }
    const FULL: u64 = 0xFFFF_FFFF;
    let mut z = Vec::new();
    for v in [size, csize, offset] {
        if v >= FULL {
            z.extend_from_slice(&v.to_le_bytes());
        }
    }
    if !z.is_empty() {
        ex.extend_from_slice(&1u16.to_le_bytes());
        ex.extend_from_slice(&u16::try_from(z.len()).ok()?.to_le_bytes());
        ex.extend_from_slice(&z);
    }
    let mut out = record.get(..46)?.to_vec();
    let mut put = |at: usize, v: &[u8]| out.get_mut(at..at + v.len()).map(|d| d.copy_from_slice(v));
    let small = |v: u64| u32::try_from(v.min(FULL)).unwrap_or(u32::MAX).to_le_bytes();
    put(20, &small(csize))?;
    put(24, &small(size))?;
    put(30, &u16::try_from(ex.len()).ok()?.to_le_bytes())?;
    put(42, &small(offset))?;
    if !z.is_empty() {
        put(6, &le16(record, 6)?.max(45).to_le_bytes())?;
    }
    out.extend_from_slice(name);
    out.extend_from_slice(&ex);
    out.extend_from_slice(comment);
    Some(out)
}

/// The end of a zip: (ZIP64 records when needed and) the end of central directory record.
fn footer(cd_start: u64, cd_size: u64, entries: u64, comment: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(98 + comment.len());
    if entries >= 0xFFFF || cd_start >= 0xFFFF_FFFF || cd_size >= 0xFFFF_FFFF {
        b.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        b.extend_from_slice(&44u64.to_le_bytes());
        b.extend_from_slice(&45u16.to_le_bytes());
        b.extend_from_slice(&45u16.to_le_bytes());
        b.extend_from_slice(&[0; 8]);
        b.extend_from_slice(&entries.to_le_bytes());
        b.extend_from_slice(&entries.to_le_bytes());
        b.extend_from_slice(&cd_size.to_le_bytes());
        b.extend_from_slice(&cd_start.to_le_bytes());
        b.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&cd_start.saturating_add(cd_size).to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
    }
    let comment = comment.get(..comment.len().min(0xFFFF)).unwrap_or_default();
    let n16 = u16::try_from(entries).unwrap_or(u16::MAX).to_le_bytes();
    let small = |v: u64| u32::try_from(v).unwrap_or(u32::MAX).to_le_bytes();
    b.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&n16);
    b.extend_from_slice(&n16);
    b.extend_from_slice(&small(cd_size));
    b.extend_from_slice(&small(cd_start));
    b.extend_from_slice(&u16::try_from(comment.len()).unwrap_or(0).to_le_bytes());
    b.extend_from_slice(comment);
    b
}

/// Brings `zip` up to date with `dir`, the folder it was unpacked to, compressing only what
/// changed. Entries of unchanged files stay where they are, untouched; changed and new files
/// are compressed (in `staging`) and written over the old central directory, followed by a new
/// one, which leaves out deleted files (as appending to a zip does: readers such as 7-Zip refuse
/// a second directory). A file counts as unchanged when its size and time are those last
/// recorded as matching (see [`Manifest`]), else when its CRC matches. Replaced entries stay as
/// dead space until that is a fifth of the zip; then it is rewritten from the entries still in
/// use, copied without recompressing. A failed write puts the old directory back. Returns how
/// many files were written.
fn update_zip(dir: &Path, zip: &Path, staging: &Path) -> Result<usize, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", zip.display());
    let known = read_manifest(dir);
    let fz = std::fs::OpenOptions::new().read(true).write(true).open(zip).map_err(|e| err(&e))?;
    let meta = fz.metadata().map_err(|e| err(&e))?;
    let old_len = meta.len();
    // Written by something else since: what was recorded may no longer hold.
    let trusted = known.zip == (old_len, stamp(&meta));
    let mut a = ZipArchive::new(&fz).map_err(|e| err(&e))?;
    if a.offset() != 0 {
        return Err(err(&"data before the archive"));
    }
    let comment = a.comment().to_vec();
    // By unpacked path; a later duplicate wins, as in unpacking. (index, size, CRC, folder,
    // bytes of its header and data)
    let mut old: HashMap<String, (usize, u64, u32, bool, u64)> = HashMap::new();
    // Where the central directory starts, and where the last entry's data ends.
    let (mut cd_start, mut data_end) = (old_len, 0u64);
    for i in 0..a.len() {
        let f = a.by_index_raw(i).map_err(|e| err(&e))?;
        let end = f.data_start().ok_or_else(|| err(&"entry without data"))?.saturating_add(f.compressed_size());
        cd_start = cd_start.min(f.central_header_start());
        data_end = data_end.max(end);
        let Some(name) = f.enclosed_name() else { continue };
        old.insert(rel_of(&name), (i, f.size(), f.crc32(), f.is_dir(), end.saturating_sub(f.header_start())));
    }
    if a.is_empty() || data_end > cd_start {
        return Err(err(&"unusual layout"));
    }
    let found = walk(dir)?;
    let (mut keep, mut write, mut files) = (Vec::new(), Vec::new(), HashMap::new());
    for f in &found {
        let same = old.get(&f.rel).filter(|o| {
            o.3 == f.dir
                && (f.dir
                    || o.1 == f.size && ((trusted && known.files.get(&f.rel) == Some(&(f.size, f.time))) || crc_of(&f.path).is_ok_and(|c| c == o.2)))
        });
        match same {
            Some(o) => keep.push((o.0, o.4)),
            None => write.push(f),
        }
        if !f.dir {
            files.insert(f.rel.clone(), (f.size, f.time));
        }
    }
    if write.is_empty() && keep.len() == a.len() {
        drop(a);
        write_marker(dir, zip, &files)?;
        return Ok(0);
    }
    keep.sort_unstable();
    // The changed files, compressed into a zip of their own.
    let part = staging.join("changed.zip");
    let mut w = ZipWriter::new(File::create(&part).map_err(|e| err(&e))?);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated).compression_level(Some(6));
    for f in &write {
        if f.dir {
            w.add_directory(f.rel.as_str(), opts).map_err(|e| err(&e))?;
        } else {
            w.start_file(f.rel.as_str(), opts.large_file(f.size >= 1 << 31)).map_err(|e| err(&e))?;
            io::copy(&mut File::open(&f.path).map_err(|e| err(&e))?, &mut w).map_err(|e| err(&e))?;
        }
    }
    w.finish().map_err(|e| err(&e))?;
    let fp = File::open(&part).map_err(|e| err(&e))?;
    let mut p = ZipArchive::new(&fp).map_err(|e| err(&e))?;
    // (header start, bytes, size, compressed size, central record)
    let mut added = Vec::with_capacity(p.len());
    for j in 0..p.len() {
        let f = p.by_index_raw(j).map_err(|e| err(&e))?;
        let end = f.data_start().ok_or_else(|| err(&"entry without data"))?.saturating_add(f.compressed_size());
        let record = central_record(&fp, f.central_header_start())?;
        // A data descriptor would follow the data, outside what is copied.
        if le16(&record, 8).is_none_or(|flags| flags & 8 != 0) {
            return Err(err(&"unexpected data descriptor"));
        }
        added.push((f.header_start(), end.saturating_sub(f.header_start()), f.size(), f.compressed_size(), record));
    }
    let live: u64 = keep.iter().map(|k| k.1).chain(added.iter().map(|n| n.1)).sum();
    if cd_start.saturating_sub(keep.iter().map(|k| k.1).sum()) > (live / 4).max(1 << 20) {
        // Rewrite, copying compressed data as it is.
        let out = zip.with_extension("zip.part");
        let mut w = ZipWriter::new(File::create(&out).map_err(|e| err(&e))?);
        let copied = (|| {
            for &(i, _) in &keep {
                w.raw_copy_file(a.by_index_raw(i)?)?;
            }
            for j in 0..p.len() {
                w.raw_copy_file(p.by_index_raw(j)?)?;
            }
            w.set_raw_comment(comment.into_boxed_slice())?;
            w.finish()?.sync_all()?;
            Ok::<(), zip::result::ZipError>(())
        })();
        drop(a);
        drop(p);
        drop(fz);
        if let Err(e) = copied.map_err(|e| err(&e)).and_then(|()| std::fs::rename(&out, zip).map_err(|e| err(&e))) {
            let _ = std::fs::remove_file(&out);
            return Err(e);
        }
        write_marker(dir, zip, &files)?;
        log::info!("{}: rewritten without dead space, {} files compressed", zip.display(), write.len());
        return Ok(write.len());
    }
    let mut records = Vec::with_capacity(keep.len() + added.len());
    for &(i, _) in &keep {
        let pos = a.by_index_raw(i).map_err(|e| err(&e))?.central_header_start();
        records.push(central_record(&fz, pos)?);
    }
    drop(a);
    let tail = read_at(&fz, cd_start, usize::try_from(old_len - cd_start).map_err(|e| err(&e))?).map_err(|e| err(&e))?;
    let appended = (|| {
        let mut out = &fz;
        let mut pos = out.seek(SeekFrom::Start(cd_start)).map_err(|e| err(&e))?;
        let mut bw = io::BufWriter::with_capacity(1 << 20, out);
        for (start, len, size, csize, record) in &added {
            let mut src = &fp;
            src.seek(SeekFrom::Start(*start)).map_err(|e| err(&e))?;
            let copied = io::copy(&mut src.take(*len), &mut bw).map_err(|e| err(&e))?;
            if copied != *len {
                return Err(err(&"short copy"));
            }
            records.push(relocated(record, *size, *csize, pos).ok_or_else(|| err(&"bad central directory record"))?);
            pos = pos.saturating_add(*len);
        }
        let new_cd = pos;
        for r in &records {
            bw.write_all(r).map_err(|e| err(&e))?;
        }
        let cd_size = records.iter().map(|r| r.len() as u64).sum();
        bw.write_all(&footer(new_cd, cd_size, records.len() as u64, &comment)).map_err(|e| err(&e))?;
        bw.flush().map_err(|e| err(&e))?;
        drop(bw);
        let end = out.stream_position().map_err(|e| err(&e))?;
        fz.set_len(end).map_err(|e| err(&e))?;
        fz.sync_all().map_err(|e| err(&e))
    })();
    if let Err(e) = appended {
        let mut out = &fz;
        let restored = out.seek(SeekFrom::Start(cd_start)).and_then(|_| out.write_all(&tail)).and_then(|()| fz.set_len(old_len));
        if let Err(r) = restored.and_then(|()| fz.sync_all()) {
            log::error!("{}: the old central directory could not be put back: {r}", zip.display());
        }
        return Err(e);
    }
    drop(p);
    drop(fp);
    drop(fz);
    write_marker(dir, zip, &files)?;
    log::info!("{}: updated in place, {} files compressed, {} kept", zip.display(), write.len(), keep.len());
    Ok(write.len())
}

/// Deletes an unpacked folder (only one with its marker, which goes too). The zip stays.
pub fn delete_unpacked(dir: &Path) -> Result<(), String> {
    if !marker(dir).is_file() {
        return Err(format!("{} is not an unzipped session", dir.display()));
    }
    std::fs::remove_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::remove_file(marker(dir)).map_err(|e| e.to_string())
}

fn stem(path: &Path) -> String {
    soundcraft_engine::io::sanitize_name(&path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
}

/// The installed 7-Zip, if any.
fn seven_zip() -> Option<PathBuf> {
    let installed = ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|d| PathBuf::from(d).join("7-Zip").join("7z.exe"));
    let on_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .flat_map(|d| ["7z.exe", "7z", "7zz", "7za"].map(|n| d.join(n)));
    installed.chain(on_path).find(|p| p.is_file())
}

fn run_7z(exe: &Path, cwd: &Path, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let mut c = Command::new(exe);
    c.args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // no console window
    }
    let out = c.output().map_err(|e| format!("7-Zip: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("7-Zip: {}", String::from_utf8_lossy(&out.stderr).trim())) }
}

/// Unpacks `zip` into `dest`. Entries pointing outside it are refused.
fn extract(zip: &Path, dest: &Path) -> Result<(), String> {
    let mut a = open_archive(zip)?;
    if a.len() > MAX_ENTRIES {
        return Err("the zip holds too many files".into());
    }
    let mut total = 0u64;
    let mut unsupported = false;
    for i in 0..a.len() {
        let f = a.by_index_raw(i).map_err(|e| e.to_string())?;
        total = total.saturating_add(f.size());
        if f.enclosed_name().is_none() || f.is_symlink() {
            return Err(format!("the zip has an unsafe entry: {}", f.name().unwrap_or_default()));
        }
        unsupported |= !matches!(f.compression(), CompressionMethod::Stored | CompressionMethod::Deflated);
    }
    if total > MAX_BYTES {
        return Err("the zip unpacks to more than 200 GB".into());
    }
    if unsupported {
        let exe = seven_zip().ok_or("this zip uses a compression method that needs 7-Zip installed")?;
        let mut out = std::ffi::OsString::from("-o");
        out.push(dest);
        return run_7z(&exe, dest, &["x".as_ref(), "-y".as_ref(), &out, "--".as_ref(), zip.as_os_str()]);
    }
    for i in 0..a.len() {
        let f = a.by_index(i).map_err(|e| e.to_string())?;
        let Some(name) = f.enclosed_name() else { continue };
        let path = dest.join(name);
        let (dir, is_dir, size) = (if f.is_dir() { Some(path.as_path()) } else { path.parent() }, f.is_dir(), f.size());
        if let Some(d) = dir {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        if !is_dir {
            let mut out = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            io::copy(&mut f.take(size), &mut out).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

fn extract_session(zip: &Path, temp: &Path, entry: &str) -> Result<PathBuf, String> {
    let dest = new_dir(temp, &stem(zip))?;
    // The path of an entry as `extract` writes it.
    let session = open_archive(zip)?.by_name(entry).ok().and_then(|f| f.enclosed_name()).map(|n| dest.join(n));
    let from = std::path::absolute(zip).unwrap_or_else(|_| zip.to_path_buf());
    let marked = std::fs::write(marker(&dest), from.to_string_lossy().as_bytes()).map_err(|e| e.to_string());
    let result = marked.and_then(|()| extract(zip, &dest)).and_then(|()| {
        // A method only 7-Zip reads: `by_name` fails, the entry's own name is the path.
        let path = session.unwrap_or_else(|| dest.join(entry));
        if path.is_file() { Ok(path) } else { Err(format!("{entry} was not unpacked")) }
    });
    if result.is_ok()
        && let Err(e) = remember_unpacked(&dest, &from)
    {
        // Only costs the first save a read of every file.
        log::warn!("{}: {e}", dest.display());
    }
    if result.is_err() {
        // The folder was created just above, so it holds only this unpacking.
        let _ = delete_unpacked(&dest);
    }
    result
}

/// Opens the zipped session at `path`: at once when it holds one session, else after asking.
pub fn open(app: &mut SoundApp, path: String) {
    if app.zip.is_some() {
        app.ui.status = "A zip is already being worked on".into();
        return;
    }
    let zip = PathBuf::from(&path);
    let listed = open_archive(&zip).map(|a| session_entries(a.file_names().filter_map(Result::ok).map(|n| n.into_owned())));
    match listed {
        Err(e) => app.ui.status = e,
        Ok(sessions) => match sessions.as_slice() {
            [] => app.ui.status = "No .scraft or .ptx session in this zip".into(),
            [one] => start_extract(app, zip, one.clone()),
            _ => app.zip = Some(ZipJob::Pick { zip, sessions }),
        },
    }
    if app.zip.is_none() {
        log::warn!("{path}: {}", app.ui.status);
    }
}

fn start_extract(app: &mut SoundApp, zip: PathBuf, entry: String) {
    let temp = temp_dir(app);
    app.ui.status = "Unzipping…".into();
    let job = std::thread::Builder::new().name("unzip-session".into()).spawn(move || extract_session(&zip, &temp, &entry));
    match job {
        Ok(h) => app.zip = Some(ZipJob::Extracting(h)),
        Err(e) => app.ui.status = format!("cannot unzip: {e}"),
    }
}

/// Compresses what is in the folder `dir` into the new archive `out`.
fn compress(dir: &Path, out: &Path, exe: Option<&Path>) -> Result<(), String> {
    if let Some(exe) = exe {
        let mut args: Vec<&std::ffi::OsStr> = ["a", "-tzip", "-mx=9", "-mfb=258", "-mpass=15", "-mmt=on", "--"].map(AsRef::as_ref).into();
        args.extend([out.as_os_str(), "*".as_ref()]);
        return run_7z(exe, dir, &args);
    }
    let err = |e: &dyn std::fmt::Display| format!("zip: {e}");
    let mut w = ZipWriter::new(File::create(out).map_err(|e| err(&e))?);
    // ZIP64 only for files that need it: on a folder it writes sizes 7-Zip cannot open.
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated).compression_level(Some(9));
    let mut dirs = vec![String::new()];
    while let Some(sub) = dirs.pop() {
        for entry in std::fs::read_dir(dir.join(&sub)).map_err(|e| err(&e))? {
            let entry = entry.map_err(|e| err(&e))?;
            let rel = format!("{sub}{}", entry.file_name().to_string_lossy());
            if entry.path().is_dir() {
                w.add_directory(rel.as_str(), opts).map_err(|e| err(&e))?;
                dirs.push(format!("{rel}/"));
            } else {
                let mut f = File::open(entry.path()).map_err(|e| err(&e))?;
                let large = f.metadata().map_or(true, |m| m.len() >= 1 << 31);
                w.start_file(rel.as_str(), opts.large_file(large)).map_err(|e| err(&e))?;
                io::copy(&mut f, &mut w).map_err(|e| err(&e))?;
            }
        }
    }
    w.finish().map_err(|e| err(&e))?.sync_all().map_err(|e| err(&e))
}

/// Zips what is in `dir` to `target`, by way of `staging`: the old file stays until the new one
/// is complete.
fn zip_folder(dir: &Path, staging: &Path, target: &Path) -> Result<PathBuf, String> {
    let made = staging.join("out.zip");
    compress(dir, &made, seven_zip().as_deref())?;
    // Another drive: rename cannot move it, so copy beside the target and rename there.
    if std::fs::rename(&made, target).is_err() {
        let part = target.with_extension("zip.part");
        std::fs::copy(&made, &part).and_then(|_| std::fs::rename(&part, target)).map_err(|e| format!("{}: {e}", target.display()))?;
    }
    Ok(target.to_path_buf())
}

/// Writes `session` as a normal session folder in a scratch folder and zips it to `target`.
fn write_zip(session: &soundcraft_model::Session, temp: &Path, target: &Path) -> Result<PathBuf, String> {
    let name = stem(target);
    let staging = new_dir(temp, ".zipping")?;
    let result = (|| {
        let content = staging.join("content");
        let folder = content.join(&name);
        std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
        let file = folder.join(format!("{name}.{}", soundcraft_model::SESSION_EXTENSION));
        let mut session = session.clone();
        session.name.clone_from(&name);
        soundcraft_engine::io::save_session_snapshot(&session, &file.to_string_lossy()).map_err(|e| e.to_string())?;
        zip_folder(&content, &staging, target)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// Updates `zip` from the folder `dir` it was unpacked to: in place, else zipped again.
fn update_from(dir: &Path, zip: &Path, staging: &Path) -> Result<PathBuf, String> {
    match update_zip(dir, zip, staging) {
        Ok(_) => Ok(zip.to_path_buf()),
        Err(e) => {
            log::warn!("{e}; zipping the whole session again");
            let found = walk(dir)?;
            zip_folder(dir, staging, zip)?;
            let files = found.into_iter().filter(|f| !f.dir).map(|f| (f.rel, (f.size, f.time))).collect();
            if let Err(e) = write_marker(dir, zip, &files) {
                log::warn!("{e}");
            }
            Ok(zip.to_path_buf())
        }
    }
}

/// After a save: when the session file is in an unpacked zip, brings that zip up to date.
pub fn update(app: &mut SoundApp) {
    let Some((dir, zip)) = app.engine.path.as_deref().and_then(|p| origin(Path::new(p))) else { return };
    finish(app);
    let temp = temp_dir(app);
    app.ui.status = "Updating zip…".into();
    let job = std::thread::Builder::new().name("zip-update".into()).spawn(move || {
        let staging = new_dir(&temp, ".zipping")?;
        let result = update_from(&dir, &zip, &staging);
        let _ = std::fs::remove_dir_all(&staging);
        result
    });
    match job {
        Ok(h) => app.zip = Some(ZipJob::Saving(h)),
        Err(e) => app.ui.status = format!("cannot update the zip: {e}"),
    }
}

fn saved(app: &mut SoundApp, h: JoinHandle<Result<PathBuf, String>>) {
    app.ui.status = match h.join().unwrap_or_else(|_| Err("zipping failed".into())) {
        Ok(zip) => format!("Saved {}", zip.display()),
        Err(e) => e,
    };
    log::info!("{}", app.ui.status);
}

/// Waits for a zip still being written (before closing).
pub fn finish(app: &mut SoundApp) {
    match app.zip.take() {
        Some(ZipJob::Saving(h)) => saved(app, h),
        job => app.zip = job,
    }
}

/// Starts saving the open session as a zip at `path`; the open session stays as it is.
pub fn save(app: &mut SoundApp, path: &str) -> Result<(), String> {
    if app.zip.is_some() {
        return Err("A zip is already being worked on".into());
    }
    let target = PathBuf::from(if is_zip(path) { path.to_string() } else { format!("{path}.zip") });
    app.capture_plugin_states();
    let session = app.engine.session().clone();
    let temp = temp_dir(app);
    app.ui.status = "Zipping…".into();
    let job = std::thread::Builder::new()
        .name("zip-session".into())
        .spawn(move || write_zip(&session, &temp, &target))
        .map_err(|e| format!("cannot zip: {e}"))?;
    app.zip = Some(ZipJob::Saving(job));
    Ok(())
}

/// File › Save Session As › Zip Session: the system save dialog, else a path prompt.
pub fn pick_and_save(app: &mut SoundApp) {
    let name = app.engine.session().name.clone();
    let dir = app
        .engine
        .path
        .as_deref()
        .and_then(|p| Path::new(p).parent())
        .map_or_else(|| PathBuf::from(&app.dialogs.project_defaults.dir), Path::to_path_buf);
    let default = dir.join(format!("{name}.zip")).to_string_lossy().into_owned();
    if let Some(picked) = app.services.pick_save.as_ref().map(|pick| pick("session.save_zip", &default)) {
        if let Some(file) = picked
            && let Err(e) = save(app, &file)
        {
            app.ui.status = e;
        }
        return;
    }
    app.dialogs.open = Some(crate::dialogs::Dialog::PathPrompt {
        cmd: "session.save_zip".into(),
        title: "Save Zip Session".into(),
        path: default,
        key: "path".into(),
    });
}

/// The picker of a zip with several sessions, and the progress window; collects finished work.
pub fn window(app: &mut SoundApp, ctx: &egui::Context) {
    let Some(job) = app.zip.take() else { return };
    match job {
        ZipJob::Pick { zip, sessions } => {
            let mut answer: Option<Option<String>> = None;
            egui::Modal::new(egui::Id::new("zip_pick")).show(ctx, |ui| {
                ui.set_width(440.0);
                ui.label(egui::RichText::new("Which session?").font(bold(13.0)));
                ui.label(zip.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    for s in &sessions {
                        if ui.button(s).clicked() {
                            answer = Some(Some(s.clone()));
                        }
                    }
                });
                ui.separator();
                if ui.button("Cancel").clicked() {
                    answer = Some(None);
                }
            });
            match answer {
                Some(Some(entry)) => start_extract(app, zip, entry),
                Some(None) => {}
                None => app.zip = Some(ZipJob::Pick { zip, sessions }),
            }
        }
        ZipJob::Extracting(h) if h.is_finished() => match h.join().unwrap_or_else(|_| Err("unzipping failed".into())) {
            Ok(session) => crate::dialogs::start_open(app, session.to_string_lossy().into_owned()),
            Err(e) => app.ui.status = e,
        },
        ZipJob::Saving(h) if h.is_finished() => saved(app, h),
        job => {
            let text = if matches!(job, ZipJob::Saving(_)) { "Zipping session…" } else { "Unzipping session…" };
            egui::Modal::new(egui::Id::new("zip_busy")).show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(text);
                });
            });
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            app.zip = Some(job);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn session_entries_skips_metadata_and_backups() {
        let names =
            ["A/A.ptx", "A/Session File Backups/A.bak.ptx", "__MACOSX/A/._A.ptx", "A/Backups/A backup 1.scraft", "B.scraft", "A/Audio Files/x.wav"];
        assert_eq!(session_entries(names.iter().map(|s| s.to_string())), ["A/A.ptx", "B.scraft"]);
        assert_eq!(session_entries(["Session File Backups/A.ptx".to_string()].into_iter()).len(), 1);
    }

    #[test]
    fn a_session_survives_zip_and_unzip() {
        let base = std::env::temp_dir().join(format!("sc-zip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let zip = write_zip(&soundcraft_model::Session::default(), &base.join("Temp"), &base.join("Song.zip")).unwrap();
        let found = session_entries(open_archive(&zip).unwrap().file_names().filter_map(Result::ok).map(|n| n.into_owned()));
        assert_eq!(found, ["Song/Song.scraft"]);
        let a = extract_session(&zip, &base.join("Temp"), &found[0]).unwrap();
        let b = extract_session(&zip, &base.join("Temp"), &found[0]).unwrap();
        assert!(a.is_file() && b.is_file() && a != b);
        // Saving back: the folder an unpacked session is in is known, and goes into its zip.
        let (dir, from) = origin(&a).unwrap();
        assert_eq!(from, std::path::absolute(&zip).unwrap());
        std::fs::write(dir.join("new.txt"), "x").unwrap();
        let staging = new_dir(&base, "st").unwrap();
        zip_folder(&dir, &staging, &zip).unwrap();
        let names: Vec<String> = open_archive(&zip).unwrap().file_names().filter_map(Result::ok).map(|n| n.into_owned()).collect();
        assert!(names.iter().any(|n| n == "new.txt") && names.iter().any(|n| n == "Song/Song.scraft"), "{names:?}");
        delete_unpacked(&dir).unwrap();
        assert!(!dir.exists() && origin(&a).is_none() && zip.is_file());
        assert!(delete_unpacked(&base).is_err());
        // The built-in writer too (no 7-Zip).
        std::fs::create_dir_all(base.join("s/N")).unwrap();
        std::fs::write(base.join("s/N/N.scraft"), "x").unwrap();
        compress(&base.join("s"), &base.join("n.zip"), None).unwrap();
        assert!(extract_session(&base.join("n.zip"), &base.join("Temp"), "N/N.scraft").unwrap().is_file());
        if let Some(exe) = seven_zip() {
            run_7z(&exe, &base, &["t".as_ref(), base.join("n.zip").as_os_str()]).unwrap();
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Bytes deflate cannot shrink much.
    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    fn contents(zip: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut a = open_archive(zip).unwrap();
        (0..a.len())
            .map(|i| {
                let mut f = a.by_index(i).unwrap();
                let mut b = Vec::new();
                f.read_to_end(&mut b).unwrap();
                (f.name().unwrap().to_string(), b)
            })
            .collect()
    }

    #[test]
    fn saving_updates_the_zip_in_place() {
        let base = std::env::temp_dir().join(format!("sc-zip-up-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("s/Song/Audio Files")).unwrap();
        std::fs::write(base.join("s/Song/Song.scraft"), "first").unwrap();
        std::fs::write(base.join("s/Song/Audio Files/a.wav"), noise(3 << 20, 1)).unwrap();
        std::fs::write(base.join("s/Song/Audio Files/b.wav"), noise(1000, 2)).unwrap();
        let zip = base.join("Song.zip");
        // As saving zips it: with 7-Zip when installed.
        compress(&base.join("s"), &zip, seven_zip().as_deref()).unwrap();
        let session = extract_session(&zip, &base.join("Temp"), "Song/Song.scraft").unwrap();
        let (dir, from) = origin(&session).unwrap();
        assert_eq!(read_manifest(&dir).files.len(), 3);
        let staging = new_dir(&base, "st").unwrap();
        // Nothing changed: the zip is left alone.
        let before = std::fs::read(&zip).unwrap();
        assert_eq!(update_zip(&dir, &from, &staging).unwrap(), 0);
        assert_eq!(std::fs::read(&zip).unwrap(), before);
        // A save: the session file changes, a file goes, one comes. Only those two are written,
        // after everything that was there.
        std::fs::write(&session, "second, longer").unwrap();
        std::fs::remove_file(dir.join("Song/Audio Files/b.wav")).unwrap();
        std::fs::write(dir.join("Song/Audio Files/c.wav"), noise(5000, 3)).unwrap();
        assert_eq!(update_zip(&dir, &from, &staging).unwrap(), 2);
        let after = std::fs::read(&zip).unwrap();
        let entries_end = {
            let mut a = ZipArchive::new(std::io::Cursor::new(&before)).unwrap();
            (0..a.len()).map(|i| a.by_index_raw(i).unwrap().central_header_start()).min().unwrap() as usize
        };
        assert!(after.len() < before.len() + 20_000 && after.get(..entries_end) == before.get(..entries_end));
        let unpacked = |rel: &str| std::fs::read(dir.join(rel)).unwrap();
        let mut want: std::collections::BTreeMap<String, Vec<u8>> =
            ["Song/Song.scraft", "Song/Audio Files/a.wav", "Song/Audio Files/c.wav"].iter().map(|r| (r.to_string(), unpacked(r))).collect();
        want.insert("Song/".into(), Vec::new());
        want.insert("Song/Audio Files/".into(), Vec::new());
        assert_eq!(contents(&zip), want);
        // Unpacks like any zip, and 7-Zip (when installed) finds nothing wrong.
        let again = extract_session(&zip, &base.join("Temp"), "Song/Song.scraft").unwrap();
        assert_eq!(std::fs::read(&again).unwrap(), b"second, longer");
        if let Some(exe) = seven_zip() {
            run_7z(&exe, &base, &["t".as_ref(), zip.as_os_str()]).unwrap();
        }
        // Replacing the big file leaves too much dead space: rewritten, without recompressing.
        std::fs::write(dir.join("Song/Audio Files/a.wav"), noise(3 << 20, 4)).unwrap();
        assert_eq!(update_zip(&dir, &from, &staging).unwrap(), 1);
        let len = std::fs::metadata(&zip).unwrap().len();
        assert!(len < (3 << 20) + 100_000, "{len}");
        want.insert("Song/Audio Files/a.wav".into(), unpacked("Song/Audio Files/a.wav"));
        assert_eq!(contents(&zip), want);
        // The zip changed by something else: files are compared by CRC instead of trusted.
        std::fs::write(&session, "third").unwrap();
        update_zip(&dir, &from, &staging).unwrap();
        let other = base.join("other.zip");
        std::fs::copy(&zip, &other).unwrap();
        std::fs::write(&session, "fourth").unwrap();
        update_zip(&dir, &from, &staging).unwrap();
        std::fs::copy(&other, &zip).unwrap();
        assert_eq!(update_zip(&dir, &from, &staging).unwrap(), 1);
        assert_eq!(contents(&zip).get("Song/Song.scraft").map(Vec::as_slice), Some(&b"fourth"[..]));
        let _ = std::fs::remove_dir_all(&base);
    }
}
