//! Updates tracked plugins. New jars are downloaded while the server is
//! empty and swapped in before the next launch.

use crate::{modrinth, setup};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Installed by setup, so tracked without having been recorded.
const BUILT_IN: &[&str] = &["viaversion", "viabackwards", "chunky"];
/// One `project<TAB>file name` per line.
const REGISTRY: &str = ".mc-daemon-plugins";
const STAGED: &str = "mc-daemon-updates";
pub const OLD: &str = "mc-daemon-old-plugins";
/// The dashboard and the idle thread both write the registry.
static LOCK: Mutex<()> = Mutex::new(());
/// Keeps checks and installs from running over each other.
static BUSY: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct Server {
    pub software: String,
    pub mc_version: String,
}

fn jars(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("jar")))
        .collect()
}

#[derive(Clone)]
pub struct Entry {
    pub project: String,
    pub file: String,
    /// Linked by hand, so it can be unlinked.
    pub manual: bool,
}

/// Lines are `project<TAB>file`. A leading `*` marks a manual link, as
/// does a line typed by hand with spaces instead of a tab.
fn registry(working_dir: &Path) -> Vec<Entry> {
    fs::read_to_string(working_dir.join(REGISTRY))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let (project, file) = line.split_once(char::is_whitespace)?;
            Some(Entry {
                project: project.trim_start_matches('*').to_string(),
                file: file.trim().to_string(),
                manual: line.starts_with('*') || !line.contains('\t'),
            })
        })
        .collect()
}

fn edit_registry(working_dir: &Path, edit: impl FnOnce(&mut Vec<Entry>)) -> io::Result<()> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut entries = registry(working_dir);
    edit(&mut entries);
    let text: String = entries
        .iter()
        .map(|e| {
            let mark = if e.manual { "*" } else { "" };
            format!("{mark}{}\t{}\n", e.project, e.file)
        })
        .collect();
    fs::write(working_dir.join(REGISTRY), text)
}

/// `project` is a Modrinth ID or slug, `file` the jar's name in plugins/.
pub fn record(working_dir: &Path, project: &str, file: &str, manual: bool) -> io::Result<()> {
    edit_registry(working_dir, |entries| {
        entries.retain(|e| e.project != project && e.file != file);
        entries.push(Entry {
            project: project.to_string(),
            file: file.to_string(),
            manual,
        });
    })
}

pub fn unlink(working_dir: &Path, file: &str) -> io::Result<()> {
    edit_registry(working_dir, |entries| entries.retain(|e| e.file != file))
}

/// Every recorded or built-in plugin, including disabled ones.
pub fn known(working_dir: &Path) -> Vec<Entry> {
    let mut entries = registry(working_dir);
    let present = jars(&working_dir.join("plugins"));
    for slug in BUILT_IN {
        let prefix = format!("{slug}-");
        let found: Vec<String> = present
            .iter()
            .filter_map(|p| p.file_name()?.to_str().map(String::from))
            .filter(|n| n.to_ascii_lowercase().starts_with(&prefix))
            .collect();
        // Two copies: leave it to the operator.
        if let [file] = found.as_slice() {
            if !entries.iter().any(|e| e.project == *slug || e.file == *file) {
                entries.push(Entry {
                    project: slug.to_string(),
                    file: file.clone(),
                    manual: false,
                });
            }
        }
    }
    entries
}

/// Every tracked plugin that is enabled in plugins/.
fn tracked(working_dir: &Path) -> Vec<Entry> {
    let plugins = working_dir.join("plugins");
    let mut entries = known(working_dir);
    entries.retain(|e| plugins.join(&e.file).is_file());
    entries
}

/// The jar waiting to replace `project`, if any.
pub fn staged(working_dir: &Path, project: &str) -> Option<String> {
    let jar = jars(&working_dir.join(STAGED).join(project)).into_iter().next()?;
    Some(jar.file_name()?.to_string_lossy().into_owned())
}

pub fn discard_staged(working_dir: &Path, project: &str) {
    if valid_project(project) {
        let _ = fs::remove_dir_all(working_dir.join(STAGED).join(project));
    }
}

/// Safe to use as a folder name.
pub fn valid_project(project: &str) -> bool {
    !project.is_empty()
        && project.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Downloads `version` to replace `project` at the next launch.
pub fn download(
    working_dir: &Path,
    project: &str,
    version: &modrinth::VersionInfo,
) -> io::Result<String> {
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    fetch(working_dir, project, version)
}

fn fetch(working_dir: &Path, project: &str, version: &modrinth::VersionInfo) -> io::Result<String> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "bad project or file name");
    let name = Path::new(&version.file_name).file_name().ok_or_else(invalid)?;
    if !valid_project(project) {
        return Err(invalid());
    }
    let staged = working_dir.join(STAGED).join(project);
    let shown = name.to_string_lossy().into_owned();
    if staged.join(name).exists() {
        return Ok(shown);
    }
    let bytes = modrinth::download_file(&version.file_url)?;
    fs::create_dir_all(&staged)?;
    for stale in jars(&staged) {
        fs::remove_file(stale)?;
    }
    let temp = staged.join("download.tmp");
    fs::write(&temp, bytes)?;
    fs::rename(&temp, staged.join(name))?;
    Ok(shown)
}

pub fn check(working_dir: &Path, server: &Server) {
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let entries = tracked(working_dir);
    for jar in jars(&working_dir.join("plugins")) {
        let name = jar.file_name().unwrap_or_default().to_string_lossy();
        if !entries.iter().any(|e| *e.file == *name) {
            println!("[mc-daemon] {name}: not tracked, so not checked.");
        }
    }
    for Entry { project, file: current, .. } in entries {
        if let Err(e) = stage(working_dir, server, &project, &current) {
            eprintln!("[mc-daemon] couldn't check {current} for updates: {e}");
        }
    }
}

fn stage(working_dir: &Path, server: &Server, project: &str, current: &str) -> io::Result<()> {
    if !valid_project(project) {
        return Ok(());
    }
    // All builds, newest first: an outdated jar is often for an older
    // Minecraft version, so it has to be found in the unfiltered list.
    let all = modrinth::get_versions(project)?;
    let suited = setup::suitable(all.clone(), &server.software, &server.mc_version);
    let Some(best) = setup::preferred(&suited) else {
        println!(
            "[mc-daemon] {current}: no build for {} {} on Modrinth.",
            server.software, server.mc_version
        );
        return Ok(());
    };
    // Only move forward from a file Modrinth knows about, so a
    // hand-replaced build is never overwritten or downgraded.
    let position = |name: &str| all.iter().position(|v| v.file_name == name);
    let (Some(have), Some(want)) = (position(current), position(&best.file_name)) else {
        println!("[mc-daemon] {current}: not a file Modrinth lists for {project}, leaving it.");
        return Ok(());
    };
    if want >= have {
        println!(
            "[mc-daemon] {current}: newest for {} {} already.",
            server.software, server.mc_version
        );
        return Ok(());
    }
    let name = fetch(working_dir, project, best)?;
    println!("[mc-daemon] update ready: {name} (applies at the next restart)");
    Ok(())
}

/// Is anything downloaded and waiting for a restart?
fn pending(working_dir: &Path) -> bool {
    fs::read_dir(working_dir.join(STAGED))
        .into_iter()
        .flatten()
        .flatten()
        .any(|folder| !jars(&folder.path()).is_empty())
}

/// Passes console lines on to the server, except the daemon's own:
/// `update` checks now, `update now` also restarts to install.
pub fn intercept(
    working_dir: PathBuf,
    server: Option<Server>,
    lines: Receiver<String>,
    forward: Sender<String>,
    tx: Sender<String>,
    running: Arc<AtomicBool>,
) {
    let server = server.map(Arc::new);
    thread::spawn(move || {
        for line in lines {
            let restart = match line.trim().trim_start_matches('/').to_ascii_lowercase().as_str() {
                "update" => false,
                "update now" => true,
                _ => {
                    if forward.send(line).is_err() {
                        break;
                    }
                    continue;
                }
            };
            let Some(server) = server.clone() else {
                println!("[mc-daemon] can't tell this server's software or version, so no update check.");
                continue;
            };
            let (dir, tx, running) = (working_dir.clone(), tx.clone(), running.clone());
            // Downloads take a while, so don't hold up the console.
            thread::spawn(move || force(&dir, &server, restart, &tx, &running));
        }
    });
}

fn force(dir: &Path, server: &Server, restart: bool, tx: &Sender<String>, running: &AtomicBool) {
    println!("[mc-daemon] checking for plugin updates...");
    check(dir, server);
    if !pending(dir) {
        println!("[mc-daemon] no updates to install.");
        return;
    }
    if !running.load(Ordering::SeqCst) {
        println!("[mc-daemon] updates will install when the server starts.");
        return;
    }
    if !restart {
        println!("[mc-daemon] type \"update now\" to restart and install them.");
        return;
    }
    let _ = tx.send("say Restarting in 30 seconds to update plugins.".to_string());
    thread::sleep(Duration::from_secs(30));
    // Stopped in the meantime: don't bring it back.
    if !running.load(Ordering::SeqCst) {
        return;
    }
    // The restart sentinel makes the daemon relaunch after `stop`.
    if let Err(e) = fs::write(dir.join(crate::SENTINEL_NAME), "") {
        eprintln!("[mc-daemon] couldn't request a restart: {e}");
        return;
    }
    let _ = tx.send("stop".to_string());
}

/// Call only while the server is stopped. Replaced jars are kept in
/// `mc-daemon-old-plugins/` so an update can be undone.
pub fn apply(working_dir: &Path) {
    let _busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let plugins = working_dir.join("plugins");
    let old = working_dir.join(OLD);
    let entries = tracked(working_dir);
    for folder in fs::read_dir(working_dir.join(STAGED)).into_iter().flatten().flatten() {
        let project = folder.file_name().to_string_lossy().into_owned();
        let Some(new) = jars(&folder.path()).into_iter().next() else {
            continue;
        };
        let Some(name) = new.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Removed since it was staged: don't bring it back.
        let Some(entry) = entries.iter().find(|e| e.project == project) else {
            let _ = fs::remove_file(&new);
            continue;
        };
        let current = &entry.file;
        let result = (|| {
            fs::create_dir_all(&old)?;
            fs::rename(plugins.join(current), old.join(current))?;
            if let Err(e) = fs::rename(&new, plugins.join(name)) {
                let _ = fs::rename(old.join(current), plugins.join(current));
                return Err(e);
            }
            record(working_dir, &project, name, entry.manual)
        })();
        match result {
            Ok(()) => println!("[mc-daemon] updated {current} to {name}"),
            Err(e) => eprintln!("[mc-daemon] couldn't update {current}: {e}"),
        }
    }
}
