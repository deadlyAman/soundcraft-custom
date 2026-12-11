//! Zipped sessions: opening a `.zip` that holds a `.scraft` or `.ptx` session, and File ›
//! Save Session As › Zip Session. Both work in the data folder's `Temp`, on a worker thread.
//! Saving a session that came out of a zip writes the unpacked copy and then the zip again.
//! `<unpacked folder>.zipfrom`, beside the folder, holds the zip's path.
//! 7-Zip is used when installed (best Deflate settings; methods the built-in reader lacks).

use crate::SoundApp;
use crate::theme::bold;
use std::fs::File;
use std::io::{self, Read};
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
        let zip = std::fs::read_to_string(marker(dir)).ok()?;
        Some((dir.to_path_buf(), PathBuf::from(zip)))
    })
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
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated).compression_level(Some(9)).large_file(true);
    let mut dirs = vec![String::new()];
    while let Some(sub) = dirs.pop() {
        for entry in std::fs::read_dir(dir.join(&sub)).map_err(|e| err(&e))? {
            let entry = entry.map_err(|e| err(&e))?;
            let rel = format!("{sub}{}", entry.file_name().to_string_lossy());
            if entry.path().is_dir() {
                w.add_directory(rel.as_str(), opts).map_err(|e| err(&e))?;
                dirs.push(format!("{rel}/"));
            } else {
                w.start_file(rel.as_str(), opts).map_err(|e| err(&e))?;
                io::copy(&mut File::open(entry.path()).map_err(|e| err(&e))?, &mut w).map_err(|e| err(&e))?;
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

/// After a save: when the session file is in an unpacked zip, zips that folder back over it.
pub fn update(app: &mut SoundApp) {
    let Some((dir, zip)) = app.engine.path.as_deref().and_then(|p| origin(Path::new(p))) else { return };
    finish(app);
    let temp = temp_dir(app);
    app.ui.status = "Updating zip…".into();
    let job = std::thread::Builder::new().name("zip-update".into()).spawn(move || {
        let staging = new_dir(&temp, ".zipping")?;
        let result = zip_folder(&dir, &staging, &zip);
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
        let _ = std::fs::remove_dir_all(&base);
    }
}
