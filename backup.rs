//! Copies the world folders with saving switched off so the files hold
//! still. Scheduled, idle-triggered backups only run while the server is
//! empty (and abort if a player joins mid-copy); a manual `/backup` runs
//! regardless of who's online — see `Trigger`.

use crate::chunky;
use crate::drive;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DIR: &str = "backups";
const SAVE_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Settings {
    pub every_hours: u64,
    pub keep: usize,
    /// `None` = Drive upload disabled, `run()` behaves exactly as before.
    /// When `Some`, the backup is uploaded to every currently-linked
    /// Drive account (there may be zero, one, or several — see
    /// `drive::upload_all`'s doc comment); this field no longer implies
    /// any particular account is linked.
    pub drive: Option<drive::Settings>,
}

/// Sends `save-on` however the backup ends.
struct SaveOff<'a>(&'a Sender<String>);

impl Drop for SaveOff<'_> {
    fn drop(&mut self) {
        let _ = self.0.send("save-on".to_string());
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Finished backups, oldest first.
fn finished(working_dir: &Path) -> Vec<(u64, PathBuf)> {
    let mut found: Vec<(u64, PathBuf)> = fs::read_dir(working_dir.join(DIR))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let time = e.file_name().to_str()?.strip_prefix("backup-")?.parse().ok()?;
            Some((time, e.path()))
        })
        .collect();
    found.sort();
    found
}

pub fn due(working_dir: &Path, settings: &Settings) -> bool {
    finished(working_dir)
        .last()
        .map_or(true, |(t, _)| now().saturating_sub(*t) >= settings.every_hours * 3600)
}

/// Clears up after a backup that was cut off by the daemon exiting.
pub fn remove_partial(working_dir: &Path) {
    let _ = fs::remove_dir_all(working_dir.join(DIR).join("partial"));
}

/// Whether `run()` should keep bailing out of the copy if a player joins
/// (or the server stops answering) partway through, and how it should
/// log itself.
///
/// `ScheduledIdle` is the original behavior: the scheduler only calls
/// `run()` when no one's online to begin with, and `run()` re-checks that
/// during the copy so a player joining mid-backup aborts it.
///
/// `Manual` is for the console's `/backup` command: it runs "even if
/// there are players" per the daemon's manual-backup contract, so the
/// player-count re-check is skipped entirely — only a genuine daemon
/// shutdown (`running` flipping false) still aborts the copy.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    ScheduledIdle,
    Manual,
}

pub fn run(
    working_dir: &Path,
    settings: &Settings,
    tx: &Sender<String>,
    running: &AtomicBool,
    trigger: Trigger,
) -> io::Result<PathBuf> {
    match trigger {
        Trigger::ScheduledIdle => println!("[mc-daemon] no players online, starting a backup."),
        Trigger::Manual => println!("[mc-daemon] /backup requested, starting a backup."),
    }

    // Step 1: save-off, so the files hold still while we copy them.
    let log = working_dir.join("logs/latest.log");
    let start = fs::metadata(&log).map_or(0, |m| m.len());

    let send = |command: &str| {
        tx.send(command.to_string())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "console closed"))
    };
    send("save-off")?;
    let _restore = SaveOff(tx);
    send("save-all flush")?;
    // Still genuinely wait for the server to report it finished saving —
    // a blind fixed sleep can't tell a big world taking longer from one
    // that saved in a second, and would either race ahead of an
    // in-progress save or needlessly hold save-off longer than needed.
    wait_for_save(&log, start)?;

    // Step 2: copy the files and add the backup locally.
    let partial = working_dir.join(DIR).join("partial");
    remove_partial(working_dir);

    let mut last_check = Instant::now();
    let mut still_idle = || {
        if !running.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "server stopped"));
        }
        // A manual `/backup` runs regardless of who's online, so it never
        // aborts just because a player is (or joins) connected — only
        // the daemon actually shutting down, checked above, cuts it short.
        if trigger == Trigger::ScheduledIdle && last_check.elapsed() >= Duration::from_secs(3) {
            // An unanswered ping counts too: the server may be restarting.
            if !matches!(chunky::players_online(working_dir), Ok(0)) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "a player joined or the server stopped answering",
                ));
            }
            last_check = Instant::now();
        }
        Ok(())
    };

    let world = chunky::world_name(working_dir);
    let copied = (|| {
        let mut any = false;
        for suffix in ["", "_nether", "_the_end"] {
            let name = format!("{world}{suffix}");
            let source = working_dir.join(&name);
            if source.is_dir() {
                copy_dir(&source, &partial.join(&name), &mut still_idle)?;
                any = true;
            }
        }
        if !any {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no world folder found"));
        }
        still_idle()?;
        let done = working_dir.join(DIR).join(format!("backup-{}", now()));
        fs::rename(&partial, &done)?;
        Ok(done)
    })();

    let done = match copied {
        Ok(done) => done,
        Err(e) => {
            remove_partial(working_dir);
            // `_restore` still fires save-on on the way out of this
            // function, same as any other early return here.
            return Err(e);
        }
    };

    let all = finished(working_dir);
    for (_, old) in all.iter().take(all.len().saturating_sub(settings.keep)) {
        if let Err(e) = fs::remove_dir_all(old) {
            eprintln!("[mc-daemon] couldn't delete {}: {e}", old.display());
        }
    }

    // Step 3 (save-on) happens as soon as `_restore` drops at the end of
    // this function — in particular, *before* step 4 below actually
    // uploads anything, since that step only hands the work to a
    // background thread and doesn't block on it. The upload is kicked
    // off from its own thread, rather than awaited inline here, precisely
    // so that neither save-on nor this function's return ever wait on it:
    // an upload can take far longer than the local copy did.

    // Step 4: upload to every linked Drive account, asynchronously. This
    // thread outlives `run()` returning (and outlives `_restore` firing
    // save-on, which happens first, synchronously, right after this).
    // A failed upload to any one (or all) linked accounts is logged by
    // upload_all itself but was already not treated as a `run()` failure
    // even back when this call was made synchronously — that contract is
    // unchanged, it just can no longer surface through `run()`'s return
    // value at all now that the upload happens after `run()` returns.
    if let Some(drive_settings) = settings.drive.clone() {
        let working_dir = working_dir.to_path_buf();
        let done_for_upload = done.clone();
        thread::spawn(move || {
            let _ = drive::upload_all(&working_dir, &done_for_upload, &drive_settings);
        });
    }

    Ok(done)
}

/// The server's output goes straight to the terminal, so watch its log
/// for the reply to `save-all`.
fn wait_for_save(log: &Path, start: u64) -> io::Result<()> {
    let began = Instant::now();
    while began.elapsed() < SAVE_TIMEOUT {
        thread::sleep(Duration::from_millis(500));
        let Ok(mut file) = File::open(log) else {
            continue;
        };
        // A shorter file means the log was rotated.
        let from = if file.metadata()?.len() < start { 0 } else { start };
        file.seek(SeekFrom::Start(from))?;
        let mut new = Vec::new();
        file.read_to_end(&mut new)?;
        if String::from_utf8_lossy(&new).contains("Saved the game") {
            return Ok(());
        }
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "server never reported \"Saved the game\""))
}

fn copy_dir(
    from: &Path,
    to: &Path,
    check: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        // Locked by the running server on Windows, and not world data.
        if entry.file_name() == "session.lock" {
            continue;
        }
        check()?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target, check)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}