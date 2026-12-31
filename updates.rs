//! Updates tracked plugins from Modrinth or GitHub releases. New jars are downloaded while the server is
//! empty and swapped in before the next launch.

use crate::modrinth::{self, Json};
use crate::setup;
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
/// The daemon's own plugin, which makes /restart work. Installed and kept
/// up to date without being asked for.
const HELPER: &str = "WolfJTA/mcdaemonjar";
const HELPER_JAR: &str = "mc-daemon-restart";
/// The first Paper version with the command API it uses.
const HELPER_SINCE: &[u32] = &[1, 20, 6];
/// The longest a launch waits for GitHub.
const HELPER_WAIT: Duration = Duration::from_secs(15);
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

/// `project` is a Modrinth ID or slug, or a GitHub `owner/repo`; `file` the jar's name in plugins/.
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
    let jar = jars(&working_dir.join(STAGED).join(folder(project)?)).into_iter().next()?;
    Some(jar.file_name()?.to_string_lossy().into_owned())
}

pub fn discard_staged(working_dir: &Path, project: &str) {
    if let Some(folder) = folder(project) {
        let _ = fs::remove_dir_all(working_dir.join(STAGED).join(folder));
    }
}

/// The folder a project's new jar waits in. `+` can't appear in a name on
/// either site, so `owner+repo` never clashes with a Modrinth project.
fn folder(project: &str) -> Option<String> {
    (valid_project(project) || is_github(project)).then(|| project.replace('/', "+"))
}

/// Is this an `owner/repo` on GitHub rather than a Modrinth project?
pub fn is_github(project: &str) -> bool {
    let valid = |s: &str| {
        !s.is_empty()
            && !s.ends_with('.')
            && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    project.split_once('/').is_some_and(|(owner, repo)| valid(owner) && valid(repo))
}

/// `owner/repo` from the address of any page in a GitHub repository.
pub fn github_repo(address: &str) -> Option<String> {
    let address = address.trim();
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let (host, path) = rest.split_once('/')?;
    if !matches!(host.to_ascii_lowercase().as_str(), "github.com" | "www.github.com") {
        return None;
    }
    let mut parts = path.split(['/', '?', '#']);
    let (owner, repo) = (parts.next()?, parts.next()?);
    let project = format!("{owner}/{}", repo.strip_suffix(".git").unwrap_or(repo));
    is_github(&project).then_some(project)
}

fn github_get(project: &str, path: &str) -> io::Result<Json> {
    modrinth::get_json("api.github.com", &format!("/repos/{project}/releases{path}"), &[])
}

/// A release's plugin jars as (file name, address), without the source and
/// documentation jars that build tools make alongside.
fn release_jars(release: &Json) -> Vec<(String, String)> {
    let text = |asset: &Json, key: &str| Some(asset.get(key)?.as_str()?.to_string());
    release
        .get("assets")
        .and_then(|a| a.as_array())
        .unwrap_or(&[])
        .iter()
        .filter_map(|a| Some((text(a, "name")?, text(a, "browser_download_url")?)))
        .filter(|(name, _)| {
            let name = name.to_ascii_lowercase();
            name.ends_with(".jar")
                && !name.ends_with("-sources.jar")
                && !name.ends_with("-javadoc.jar")
        })
        .collect()
}

fn published(release: &Json) -> &str {
    release.get("published_at").and_then(|p| p.as_str()).unwrap_or("")
}

/// The jar in the release GitHub marks as latest, and when it came out.
fn github_newest(project: &str) -> io::Result<(modrinth::VersionInfo, String)> {
    let fail = |text: String| io::Error::new(io::ErrorKind::Other, text);
    let release = github_get(project, "/latest").map_err(|e| {
        if e.to_string().starts_with("HTTP 404") {
            fail(format!("{project} has no public release on GitHub"))
        } else {
            e
        }
    })?;
    let tag = release.get("tag_name").and_then(|t| t.as_str()).unwrap_or("").to_string();
    let found = release_jars(&release);
    let [(file_name, file_url)] = found.as_slice() else {
        return Err(fail(format!(
            "release {tag} of {project} needs exactly one plugin jar, but has {}",
            found.len()
        )));
    };
    let version = modrinth::VersionInfo {
        version_id: tag.clone(),
        version_number: tag,
        game_versions: Vec::new(),
        loaders: Vec::new(),
        file_url: file_url.clone(),
        file_name: file_name.clone(),
        dependencies: Vec::new(),
    };
    Ok((version, published(&release).to_string()))
}

pub fn github_latest(project: &str) -> io::Result<modrinth::VersionInfo> {
    github_newest(project).map(|(version, _)| version)
}

/// When the newest release holding `file` came out, if any does.
fn release_date(releases: &Json, file: &str) -> Option<String> {
    releases
        .as_array()?
        .iter()
        .filter(|r| release_jars(r).iter().any(|(name, _)| name == file))
        .map(|r| published(r).to_string())
        .max()
}

/// Is `file` a jar from one of the repository's releases?
pub fn github_lists(project: &str, file: &str) -> io::Result<bool> {
    Ok(release_date(&github_get(project, "?per_page=100")?, file).is_some())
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
    let staged = working_dir.join(STAGED).join(folder(project).ok_or_else(invalid)?);
    let shown = name.to_string_lossy().into_owned();
    if staged.join(name).exists() {
        return Ok(shown);
    }
    let bytes = if is_github(project) {
        modrinth::download_url(&version.file_url, modrinth::MAX_DOWNLOAD_BYTES)?
    } else {
        modrinth::download_file(&version.file_url)?
    };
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

/// The latest release's jar, if it should replace `current`. GitHub doesn't
/// say which servers a jar suits, so that isn't checked.
fn github_update(project: &str, current: &str) -> io::Result<Option<modrinth::VersionInfo>> {
    let (best, released) = github_newest(project)?;
    if best.file_name == current {
        println!("[mc-daemon] {current}: newest on GitHub already.");
        return Ok(None);
    }
    // As with Modrinth: only move forward, from a file that was released.
    let Some(have) = release_date(&github_get(project, "?per_page=100")?, current) else {
        println!("[mc-daemon] {current}: not in any release of {project}, leaving it.");
        return Ok(None);
    };
    if released <= have {
        println!("[mc-daemon] {current}: no newer release on GitHub.");
        return Ok(None);
    }
    Ok(Some(best))
}

/// Can this server load the helper plugin? It needs Paper or a fork of it.
fn runs_helper(working_dir: &Path, server: Option<&Server>) -> bool {
    let Some(server) = server else {
        // Started by a script, say. Only a server with plugins has this.
        return working_dir.join("plugins").is_dir();
    };
    let version: Vec<u32> = server.mc_version.split('.').map_while(|n| n.parse().ok()).collect();
    !matches!(server.software.as_str(), "spigot" | "bukkit" | "craftbukkit" | "folia")
        && version.as_slice() >= HELPER_SINCE
}

/// Installs or updates the helper plugin. Call only while the server is
/// stopped. The server still launches if this fails.
pub fn ensure_helper(working_dir: &Path, server: Option<&Server>) {
    if !runs_helper(working_dir, server) {
        let about = server.map_or("unknown server type".to_string(), |s| {
            format!("{} {}", s.software, s.mc_version)
        });
        println!("[mc-daemon] {HELPER_JAR} plugin skipped: needs Paper 1.20.6+ or a fork, not Folia ({about}).");
        return;
    }
    if let Err(e) = install_helper(working_dir, HELPER_WAIT) {
        eprintln!("[mc-daemon] couldn't check the {HELPER_JAR} plugin, launching anyway: {e}");
    }
}

fn install_helper(working_dir: &Path, wait: Duration) -> io::Result<()> {
    let plugins = working_dir.join("plugins");
    let Some(current) = helper_jar(working_dir)? else {
        return Ok(());
    };

    // Only the download runs on the thread, so one that takes too long is
    // dropped instead of changing files under a running server.
    let (tx, rx) = std::sync::mpsc::channel();
    let have = current.clone();
    thread::spawn(move || {
        let found = (|| {
            let best = match &have {
                Some(file) => github_update(HELPER, file)?,
                None => Some(github_latest(HELPER)?),
            };
            let Some(best) = best else { return Ok(None) };
            let bytes = modrinth::download_url(&best.file_url, modrinth::MAX_DOWNLOAD_BYTES)?;
            Ok(Some((best.file_name, bytes)))
        })();
        let _ = tx.send(found);
    });
    let found: io::Result<Option<(String, Vec<u8>)>> = rx
        .recv_timeout(wait)
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "GitHub took too long to answer"))?;
    let Some((name, bytes)) = found? else {
        return Ok(());
    };
    let name = Path::new(&name)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad file name"))?;

    fs::create_dir_all(&plugins)?;
    let temp = plugins.join("mc-daemon-download.tmp");
    fs::write(&temp, bytes)?;
    if let Some(current) = &current {
        let old = working_dir.join(OLD);
        fs::create_dir_all(&old)?;
        fs::rename(plugins.join(current), old.join(current))?;
    }
    fs::rename(&temp, plugins.join(name))?;
    record(working_dir, HELPER, name, false)?;
    discard_staged(working_dir, HELPER);
    match current {
        Some(current) => println!("[mc-daemon] updated {current} to {name}"),
        None => println!("[mc-daemon] installed {name}, which makes /restart work"),
    }
    Ok(())
}

/// The helper's jar in plugins/, or `Some(None)` if it isn't installed.
/// `None` means to leave it be, as when it was disabled in the panel.
fn helper_jar(working_dir: &Path) -> io::Result<Option<Option<String>>> {
    let plugins = working_dir.join("plugins");
    let recorded = registry(working_dir).into_iter().find(|e| e.project == HELPER).map(|e| e.file);
    let mut found: Vec<String> = fs::read_dir(&plugins)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            let jar = name.strip_suffix(".disabled").unwrap_or(name);
            let lower = jar.to_ascii_lowercase();
            recorded.as_deref() == Some(jar)
                || (lower.starts_with(HELPER_JAR) && lower.ends_with(".jar"))
        })
        .collect();
    if found.len() > 1 {
        println!("[mc-daemon] more than one {HELPER_JAR} jar in plugins/, leaving them.");
        return Ok(None);
    }
    let Some(file) = found.pop() else {
        return Ok(Some(None));
    };
    if file.ends_with(".disabled") {
        return Ok(None);
    }
    // Put there by hand: track it, so the panel shows where it's from.
    if recorded.as_deref() != Some(file.as_str()) {
        record(working_dir, HELPER, &file, false)?;
    }
    Ok(Some(Some(file)))
}

fn stage(working_dir: &Path, server: &Server, project: &str, current: &str) -> io::Result<()> {
    if is_github(project) {
        if let Some(best) = github_update(project, current)? {
            let name = fetch(working_dir, project, &best)?;
            println!("[mc-daemon] update ready: {name} (applies at the next restart)");
        }
        return Ok(());
    }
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
    for waiting in fs::read_dir(working_dir.join(STAGED)).into_iter().flatten().flatten() {
        let name = waiting.file_name().to_string_lossy().into_owned();
        let Some(new) = jars(&waiting.path()).into_iter().next() else {
            continue;
        };
        let Some(jar) = new.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Removed since it was staged: don't bring it back.
        let Some(entry) = entries.iter().find(|e| folder(&e.project).as_ref() == Some(&name)) else {
            let _ = fs::remove_file(&new);
            continue;
        };
        let current = &entry.file;
        let result = (|| {
            fs::create_dir_all(&old)?;
            fs::rename(plugins.join(current), old.join(current))?;
            if let Err(e) = fs::rename(&new, plugins.join(jar)) {
                let _ = fs::rename(old.join(current), plugins.join(current));
                return Err(e);
            }
            record(working_dir, &entry.project, jar, entry.manual)
        })();
        match result {
            Ok(()) => println!("[mc-daemon] updated {current} to {jar}"),
            Err(e) => eprintln!("[mc-daemon] couldn't update {current}: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_addresses() {
        for address in [
            "https://github.com/WolfJTA/mcdaemonjar",
            "https://github.com/WolfJTA/mcdaemonjar/releases/tag/V1.0.0",
            " github.com/WolfJTA/mcdaemonjar.git ",
            "https://www.GitHub.com/WolfJTA/mcdaemonjar?tab=readme#top",
        ] {
            assert_eq!(github_repo(address).as_deref(), Some("WolfJTA/mcdaemonjar"), "{address}");
        }
        for address in ["luckperms", "https://modrinth.com/plugin/chunky", "https://github.com/a", "github.com/a/.."] {
            assert_eq!(github_repo(address), None, "{address}");
        }
        assert_eq!(folder("a/b").as_deref(), Some("a+b"));
        assert_eq!(folder("chunky").as_deref(), Some("chunky"));
        assert_eq!(folder("../x"), None);
    }

    #[test]
    fn helper_needs_a_recent_paper() {
        let dir = Path::new("/nonexistent");
        let runs = |software: &str, version: &str| {
            let server = Server { software: software.into(), mc_version: version.into() };
            runs_helper(dir, Some(&server))
        };
        assert!(runs("paper", "1.20.6") && runs("leaf", "1.21") && runs("purpur", "26.1"));
        assert!(!runs("paper", "1.20.4") && !runs("folia", "1.21.11") && !runs("spigot", "1.21.11"));
        assert!(!runs_helper(dir, None));
    }

    #[test]
    fn github_release_files() {
        let releases = modrinth::parse_json(
            r#"[{"published_at":"2027-01-02T00:00:00Z","assets":[
                  {"name":"p-1.1.jar","browser_download_url":"https://x/1"},
                  {"name":"p-1.1-sources.jar","browser_download_url":"https://x/2"},
                  {"name":"notes.txt","browser_download_url":"https://x/3"}]},
                {"published_at":"2027-01-01T00:00:00Z","assets":[
                  {"name":"p-1.0.jar","browser_download_url":"https://x/4"}]}]"#,
        )
        .unwrap();
        let newest = &releases.as_array().unwrap()[0];
        assert_eq!(release_jars(newest), [("p-1.1.jar".to_string(), "https://x/1".to_string())]);
        assert!(release_date(&releases, "p-1.1.jar") > release_date(&releases, "p-1.0.jar"));
        assert_eq!(release_date(&releases, "home-made.jar"), None);
    }

    #[test]
    fn staged_github_jar_replaces_the_linked_one() {
        let dir = std::env::temp_dir().join(format!("mcd-updates-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let waiting = dir.join(STAGED).join("a+b");
        fs::create_dir_all(dir.join("plugins")).unwrap();
        fs::create_dir_all(&waiting).unwrap();
        fs::write(dir.join("plugins/p-1.0.jar"), "old").unwrap();
        fs::write(waiting.join("p-1.1.jar"), "new").unwrap();
        record(&dir, "a/b", "p-1.0.jar", true).unwrap();
        assert_eq!(staged(&dir, "a/b").as_deref(), Some("p-1.1.jar"));

        apply(&dir);
        assert_eq!(fs::read_to_string(dir.join("plugins/p-1.1.jar")).unwrap(), "new");
        assert!(!dir.join("plugins/p-1.0.jar").exists());
        assert!(dir.join(OLD).join("p-1.0.jar").exists());
        let entry = &registry(&dir)[0];
        assert_eq!((entry.project.as_str(), entry.file.as_str(), entry.manual), ("a/b", "p-1.1.jar", true));
        fs::remove_dir_all(&dir).unwrap();
    }
}
