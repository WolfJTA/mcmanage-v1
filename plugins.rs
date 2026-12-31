//! The panel's Plugins tab: what is installed, linking jars to Modrinth
//! projects or GitHub repositories, and installing from Modrinth.

use crate::settings::quote;
use crate::{modrinth, setup, updates};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::OnceLock;

static SERVER: OnceLock<Option<updates::Server>> = OnceLock::new();
const DISABLED: &str = ".disabled";

pub fn init(server: Option<updates::Server>) {
    let _ = SERVER.set(server);
}

fn server() -> Option<&'static updates::Server> {
    SERVER.get().and_then(Option::as_ref)
}

fn fail(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Other, message.to_string())
}

fn message(text: &str) -> String {
    format!("{{\"message\":{}}}", quote(text))
}

/// Answers any /api/plugins/ request with JSON. POST bodies are the jar's
/// name, then the project, one per line.
pub fn handle(
    working_dir: &Path,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &str,
) -> String {
    let mut lines = body.lines();
    let file = lines.next().unwrap_or("");
    let project = lines.next().unwrap_or("").trim();
    let param = |key: &str| query.get(key).map(String::as_str).unwrap_or("");

    let result = match (method, path.trim_start_matches("/api/plugins/")) {
        ("GET", "list") => Ok(list(working_dir)),
        ("GET", "search") => search(param("q"), param("sort"), param("offset"), param("all") == "1"),
        ("GET", "versions") => versions(param("id")),
        ("POST", "install") => install(working_dir, project, file),
        ("POST", "link") => link(working_dir, file, project),
        ("POST", "unlink") => unlink(working_dir, file),
        ("POST", "latest") => latest(working_dir, file),
        ("POST", "toggle") => toggle(working_dir, file),
        ("POST", "remove") => remove(working_dir, file),
        _ => Err(fail("unknown request")),
    };
    result.unwrap_or_else(|e| format!("{{\"error\":{}}}", quote(&e.to_string())))
}

/// Jar names in plugins/, enabled or not.
fn installed(working_dir: &Path) -> Vec<(String, u64)> {
    let mut found: Vec<(String, u64)> = fs::read_dir(working_dir.join("plugins"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let lower = name.to_ascii_lowercase();
            let jar = lower.ends_with(".jar") || lower.ends_with(".jar.disabled");
            let size = e.metadata().ok().filter(|m| m.is_file())?.len();
            jar.then_some((name, size))
        })
        .collect();
    found.sort_by_key(|(name, _)| name.to_ascii_lowercase());
    found
}

/// Only names that are really in plugins/ are acted on.
fn existing(working_dir: &Path, file: &str) -> io::Result<()> {
    if installed(working_dir).iter().any(|(n, _)| n == file) {
        Ok(())
    } else {
        Err(fail("that file is no longer in plugins/"))
    }
}

/// The plugin's likely name: "LuckPerms-Bukkit-5.4.jar" -> "luckperms".
fn guess(file: &str) -> String {
    file.split(|c: char| !c.is_alphabetic())
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn list(working_dir: &Path) -> String {
    let known = updates::known(working_dir);
    let ids: Vec<String> = known
        .iter()
        .filter(|e| !updates::is_github(&e.project))
        .map(|e| e.project.clone())
        .collect();
    // Names are a nicety: without them the IDs are shown.
    let projects = if ids.is_empty() {
        Vec::new()
    } else {
        modrinth::get_projects(&ids).unwrap_or_default()
    };
    let items: Vec<String> = installed(working_dir)
        .iter()
        .map(|(file, size)| {
            let base = file.strip_suffix(DISABLED).unwrap_or(file);
            let entry = known.iter().find(|e| e.file == base);
            let project = entry.map_or("", |e| e.project.as_str());
            let found = projects.iter().find(|(id, slug, _)| id == project || slug == project);
            let status = match entry {
                None => "untracked",
                Some(e) if e.manual => "linked",
                Some(_) => "tracked",
            };
            let waiting = entry.and_then(|e| updates::staged(working_dir, &e.project));
            format!(
                "{{\"file\":{},\"size\":{size},\"enabled\":{},\"status\":\"{status}\",\"title\":{},\"slug\":{},\"staged\":{},\"guess\":{}}}",
                quote(file),
                !file.ends_with(DISABLED),
                quote(found.map_or(project, |p| p.2.as_str())),
                quote(found.map_or(project, |p| p.1.as_str())),
                quote(&waiting.unwrap_or_default()),
                quote(&guess(file)),
            )
        })
        .collect();
    let about = server().map_or(String::new(), |s| format!("{} {}", s.software, s.mc_version));
    format!("{{\"server\":{},\"plugins\":[{}]}}", quote(&about), items.join(","))
}

fn search(query: &str, sort: &str, offset: &str, all: bool) -> io::Result<String> {
    let sort = match sort {
        "downloads" | "updated" | "newest" => sort,
        _ => "relevance",
    };
    let only = server()
        .filter(|_| !all)
        .map(|s| (s.software.as_str(), s.mc_version.as_str()));
    let hits = modrinth::search_plugins(query, 20, offset.parse().unwrap_or(0), sort, only)?;
    let items: Vec<String> = hits
        .iter()
        .map(|h| {
            format!(
                "{{\"project_id\":{},\"slug\":{},\"title\":{},\"description\":{},\"downloads\":{},\"icon_url\":{}}}",
                quote(&h.project_id),
                quote(&h.slug),
                quote(&h.title),
                quote(&h.description),
                h.downloads,
                quote(h.icon_url.as_deref().unwrap_or("")),
            )
        })
        .collect();
    Ok(format!("{{\"hits\":[{}]}}", items.join(",")))
}

fn suits(version: &modrinth::VersionInfo) -> bool {
    server().is_some_and(|s| {
        !setup::suitable(vec![version.clone()], &s.software, &s.mc_version).is_empty()
    })
}

fn versions(id: &str) -> io::Result<String> {
    let all = modrinth::get_versions(id)?;
    let suited: Vec<_> = all.iter().filter(|v| suits(v)).cloned().collect();
    let best = setup::preferred(&suited).map(|v| v.version_id.clone());
    let items: Vec<String> = all
        .iter()
        .map(|v| {
            format!(
                "{{\"id\":{},\"number\":{},\"games\":{},\"fits\":{},\"best\":{}}}",
                quote(&v.version_id),
                quote(&v.version_number),
                quote(&v.game_versions.join(", ")),
                suits(v),
                best.as_deref() == Some(v.version_id.as_str()),
            )
        })
        .collect();
    Ok(format!("{{\"versions\":[{}]}}", items.join(",")))
}

/// Puts a new jar in plugins/, or stages it if the project is already
/// there (a running server keeps its jars locked on Windows).
fn place(working_dir: &Path, project: &str, version: &modrinth::VersionInfo) -> io::Result<String> {
    let plugins = working_dir.join("plugins");
    let current = updates::known(working_dir)
        .into_iter()
        .find(|e| e.project == project && plugins.join(&e.file).is_file());
    let name = Path::new(&version.file_name)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| fail("bad file name"))?;
    if let Some(entry) = current {
        if entry.file == name {
            return Ok(format!("{name} is already installed"));
        }
        updates::download(working_dir, project, version)?;
        return Ok(format!("{name} will replace {} at the next restart", entry.file));
    }
    fs::create_dir_all(&plugins)?;
    let target = plugins.join(name);
    if target.exists() {
        return Err(fail("a file with that name is already in plugins/ (link it instead)"));
    }
    fs::write(&target, modrinth::download_file(&version.file_url)?)?;
    updates::record(working_dir, project, name, false)?;
    Ok(format!("installed {name}"))
}

/// Installs one version, then anything it requires.
fn install(working_dir: &Path, project: &str, version_id: &str) -> io::Result<String> {
    if !updates::valid_project(project) {
        return Err(fail("bad project"));
    }
    let version = modrinth::get_versions(project)?
        .into_iter()
        .find(|v| v.version_id == version_id)
        .ok_or_else(|| fail("version not found"))?;
    let mut notes = vec![place(working_dir, project, &version)?];

    let mut seen = HashSet::from([project.to_string()]);
    let mut wanted = version.dependencies;
    while let Some(id) = wanted.pop() {
        if !seen.insert(id.clone()) || updates::known(working_dir).iter().any(|e| e.project == id) {
            continue;
        }
        let outcome = (|| {
            let server = server().ok_or_else(|| fail("server version unknown"))?;
            let found = setup::versions(&id, &server.software, &server.mc_version)?;
            let best = setup::preferred(&found).ok_or_else(|| fail("no build for this server"))?;
            let likely = guess(&best.file_name);
            if let Some((file, _)) = installed(working_dir).iter().find(|(f, _)| guess(f) == likely) {
                return Ok(format!("needs {likely}, which looks like {file}"));
            }
            wanted.extend(best.dependencies.clone());
            place(working_dir, &id, best)
        })();
        notes.push(match outcome {
            Ok(note) => format!("dependency: {note}"),
            Err(e) => format!("couldn't install dependency {id}: {e}"),
        });
    }
    Ok(message(&notes.join("; ")))
}

fn link(working_dir: &Path, file: &str, project: &str) -> io::Result<String> {
    existing(working_dir, file)?;
    let base = file.strip_suffix(DISABLED).unwrap_or(file);
    if let Some(repo) = updates::github_repo(project) {
        let newest = updates::github_latest(&repo)?;
        let released = newest.file_name == base || updates::github_lists(&repo, base)?;
        updates::record(working_dir, &repo, base, true)?;
        return Ok(message(if released {
            "linked to GitHub"
        } else {
            "linked, but no release on GitHub has this exact file, so it won't update on its own. Use Get latest."
        }));
    }
    // Accept a pasted page address as well as a slug or ID.
    let project = project.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if !updates::valid_project(project) {
        return Err(fail("enter a Modrinth project name or address, or a GitHub repository address"));
    }
    let versions = modrinth::get_versions(project)?;
    if versions.is_empty() {
        return Err(fail("that project has no versions"));
    }
    updates::record(working_dir, project, base, true)?;
    Ok(message(if versions.iter().any(|v| v.file_name == base) {
        "linked"
    } else {
        "linked, but Modrinth doesn't list this exact file, so it won't update on its own. Use Get latest."
    }))
}

fn unlink(working_dir: &Path, file: &str) -> io::Result<String> {
    existing(working_dir, file)?;
    let base = file.strip_suffix(DISABLED).unwrap_or(file);
    let entry = updates::known(working_dir).into_iter().find(|e| e.file == base);
    let entry = entry.filter(|e| e.manual).ok_or_else(|| fail("that wasn't linked by hand"))?;
    updates::unlink(working_dir, base)?;
    updates::discard_staged(working_dir, &entry.project);
    Ok(message("unlinked"))
}

fn latest(working_dir: &Path, file: &str) -> io::Result<String> {
    existing(working_dir, file)?;
    let entry = updates::known(working_dir)
        .into_iter()
        .find(|e| e.file == file)
        .ok_or_else(|| fail("enable and link it first"))?;
    let best = if updates::is_github(&entry.project) {
        updates::github_latest(&entry.project)?
    } else {
        let server = server().ok_or_else(|| fail("server version unknown"))?;
        let found = setup::versions(&entry.project, &server.software, &server.mc_version)?;
        setup::preferred(&found).cloned().ok_or_else(|| fail("no build for this server"))?
    };
    if best.file_name == file {
        return Ok(message("already the latest for this server"));
    }
    let name = updates::download(working_dir, &entry.project, &best)?;
    Ok(message(&format!("{name} will install at the next restart")))
}

fn locked(e: io::Error) -> io::Error {
    fail(&format!("{e} (if the server is running, stop it first)"))
}

fn toggle(working_dir: &Path, file: &str) -> io::Result<String> {
    existing(working_dir, file)?;
    let new = match file.strip_suffix(DISABLED) {
        Some(base) => base.to_string(),
        None => format!("{file}{DISABLED}"),
    };
    let plugins = working_dir.join("plugins");
    if plugins.join(&new).exists() {
        return Err(fail("both an enabled and a disabled copy exist"));
    }
    fs::rename(plugins.join(file), plugins.join(&new)).map_err(locked)?;
    Ok(message("done, applies at the next restart"))
}

/// Moves the jar aside rather than deleting it.
fn remove(working_dir: &Path, file: &str) -> io::Result<String> {
    existing(working_dir, file)?;
    let base = file.strip_suffix(DISABLED).unwrap_or(file);
    let entry = updates::known(working_dir).into_iter().find(|e| e.file == base);
    let old = working_dir.join(updates::OLD);
    fs::create_dir_all(&old)?;
    fs::rename(working_dir.join("plugins").join(file), old.join(file)).map_err(locked)?;
    updates::unlink(working_dir, base)?;
    if let Some(entry) = entry {
        updates::discard_staged(working_dir, &entry.project);
    }
    Ok(message(&format!("moved to {}/ (its settings folder is left alone)", updates::OLD)))
}
