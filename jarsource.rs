//! Server software sources for the panel's "Server Jar" tab: lets the
//! operator switch the running `-jar` between Paper, Purpur, Leaf, or
//! Vanilla, and between Minecraft versions, without touching the config
//! file or the daemon's command line by hand.
//!
//! Each source exposes the same three lookups (`versions`, `builds`,
//! `resolve`) so the panel/JS side can treat them uniformly; the actual
//! APIs are quite different underneath:
//!
//! - **Paper**: PaperMC's "Fill" v3 API (`fill.papermc.io`). Versions come
//!   grouped by version-group from `/v3/projects/paper`; builds (with a
//!   stability channel and a direct download URL) come from
//!   `/v3/projects/paper/versions/{version}/builds`.
//! - **Purpur**: `api.purpurmc.org/v2/purpur`. Versions come from the
//!   project's own `versions` array; Purpur doesn't expose a builds list
//!   over this API, only "latest" per version
//!   (`/v2/purpur/{version}/latest/download`), so `builds` returns a
//!   single synthetic "latest" entry.
//! - **Leaf**: no dedicated API, so this reads GitHub's Releases API
//!   (`api.github.com/repos/Winds-Studio/Leaf/releases`) directly. Each
//!   release's tag is a Minecraft version (`ver-1.21.11`) or a feature
//!   branch snapshot (`ver-26.3`); the jar is whichever release asset
//!   ends in `.jar`.
//! - **Vanilla**: Mojang's public version manifest
//!   (`launchermeta.mojang.com/mc/game/version_manifest_v2.json`), which
//!   points at a per-version JSON that in turn holds the actual server
//!   jar download URL.
//!
//! Staging and installing reuses the exact same staged-swap machinery
//! `updates.rs` already has for plugins (`mc-daemon-updates/<key>/`,
//! applied at the next launch) — see `stage_for_launch` / consumed from
//! `main.rs`'s `resolve_jar`.

use crate::modrinth;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const GITHUB_API_HOST: &str = "api.github.com";
const GITHUB_USER_AGENT: &str = "mc-daemon-panel/1.0 (+https://github.com/Winds-Studio/Leaf)";
const LEAF_REPO: &str = "Winds-Studio/Leaf";

/// Where a staged server jar waits to be picked up at the next launch.
/// Lives alongside `updates::STAGED` (`mc-daemon-updates/`) but under its
/// own subfolder so a plugin project id can never collide with it.
pub const STAGED_DIR: &str = "mc-daemon-jar-update";

/// One Minecraft version a software has builds for.
#[derive(Debug, Clone)]
pub struct JarVersion {
    pub id: String,
    /// What to show next to it — usually the same as `id`, except
    /// Leaf's feature-branch tags ("26.3") aren't plain MC versions.
    pub label: String,
}

/// One concrete, installable build.
#[derive(Debug, Clone)]
pub struct JarBuild {
    /// Shown in the build picker — a build number, "latest", etc.
    pub label: String,
    /// "stable", "experimental", or empty if the source doesn't say.
    pub channel: String,
    pub download_url: String,
    pub file_name: String,
}

fn fail(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Other, message.into())
}

/// Every software this panel knows how to install, in the order shown
/// in the dropdown.
pub const SOFTWARES: &[&str] = &["paper", "purpur", "leaf", "vanilla"];

pub fn valid_software(software: &str) -> bool {
    SOFTWARES.contains(&software)
}

pub fn versions(software: &str) -> io::Result<Vec<JarVersion>> {
    match software {
        "paper" => paper_versions(),
        "purpur" => purpur_versions(),
        "leaf" => leaf_versions(),
        "vanilla" => vanilla_versions(),
        _ => Err(fail(format!("unknown software: {software}"))),
    }
}

pub fn builds(software: &str, version: &str) -> io::Result<Vec<JarBuild>> {
    match software {
        "paper" => paper_builds(version),
        "purpur" => purpur_builds(version),
        "leaf" => leaf_builds(version),
        "vanilla" => vanilla_builds(version),
        _ => Err(fail(format!("unknown software: {software}"))),
    }
}

// ---------------------------------------------------------------------
// Paper — fill.papermc.io v3
// ---------------------------------------------------------------------

const PAPER_HOST: &str = "fill.papermc.io";
const PAPER_USER_AGENT: &str = "mc-daemon-panel/1.0 (+https://papermc.io)";

fn paper_versions() -> io::Result<Vec<JarVersion>> {
    let json = modrinth::get_json(
        PAPER_HOST,
        "/v3/projects/paper",
        &[("User-Agent", PAPER_USER_AGENT)],
    )?;
    let groups = json
        .get("versions")
        .ok_or_else(|| fail("no `versions` in Paper project response"))?;
    let modrinth::Json::Object(map) = groups else {
        return Err(fail("unexpected `versions` shape from Paper"));
    };
    // Each value is an array of version strings within that version
    // group (e.g. "1.21" -> ["1.21", "1.21.1", ...]). Flatten them all,
    // newest group first isn't guaranteed by map order, so sort loosely
    // by splitting into numeric components, newest first.
    let mut all: Vec<String> = map
        .values()
        .filter_map(|v| v.as_array())
        .flat_map(|arr| arr.iter().filter_map(|s| s.as_str().map(String::from)))
        .collect();
    all.sort_by(|a, b| version_key(b).cmp(&version_key(a)));
    all.dedup();
    Ok(all
        .into_iter()
        .map(|id| JarVersion { label: id.clone(), id })
        .collect())
}

fn paper_builds(version: &str) -> io::Result<Vec<JarBuild>> {
    if !valid_version_string(version) {
        return Err(fail("bad version"));
    }
    let path = format!(
        "/v3/projects/paper/versions/{}/builds",
        modrinth::percent_encode(version)
    );
    let json = modrinth::get_json(PAPER_HOST, &path, &[("User-Agent", PAPER_USER_AGENT)])?;
    let arr = json
        .as_array()
        .ok_or_else(|| fail("expected an array of Paper builds"))?;

    let mut out = Vec::new();
    for build in arr {
        let id = build.get("id").and_then(|v| match v {
            modrinth::Json::Number(n) => Some(*n as i64),
            _ => None,
        });
        let Some(id) = id else { continue };
        let channel = build
            .get("channel")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let download = build
            .get("downloads")
            .and_then(|d| d.get("server:default"));
        let Some(download) = download else { continue };
        let Some(url) = download.get("url").and_then(|u| u.as_str()) else {
            continue;
        };
        let name = download
            .get("name")
            .and_then(|n| n.as_str())
            .map(String::from)
            .unwrap_or_else(|| format!("paper-{version}-{id}.jar"));
        out.push(JarBuild {
            label: format!("build {id}"),
            channel,
            download_url: url.to_string(),
            file_name: name,
        });
    }
    // Newest build first — the API's own order isn't documented as
    // newest-first, so sort by the numeric build id to be sure.
    out.sort_by(|a, b| {
        let num = |b: &JarBuild| {
            b.label
                .strip_prefix("build ")
                .and_then(|n| n.parse::<i64>().ok())
                .unwrap_or(0)
        };
        num(b).cmp(&num(a))
    });
    Ok(out)
}

// ---------------------------------------------------------------------
// Purpur — api.purpurmc.org v2
// ---------------------------------------------------------------------

const PURPUR_HOST: &str = "api.purpurmc.org";
const PURPUR_USER_AGENT: &str = "mc-daemon-panel/1.0 (+https://purpurmc.org)";

fn purpur_versions() -> io::Result<Vec<JarVersion>> {
    let json = modrinth::get_json(
        PURPUR_HOST,
        "/v2/purpur",
        &[("User-Agent", PURPUR_USER_AGENT)],
    )?;
    let arr = json
        .get("versions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| fail("no `versions` in Purpur project response"))?;
    let mut all: Vec<String> = arr.iter().filter_map(|v| v.as_str().map(String::from)).collect();
    all.sort_by(|a, b| version_key(b).cmp(&version_key(a)));
    Ok(all
        .into_iter()
        .map(|id| JarVersion { label: id.clone(), id })
        .collect())
}

/// Purpur's public API only exposes "the latest build for this
/// version" as a download, not a browsable build list, so this surfaces
/// one synthetic entry. `/v2/purpur/{version}` does return the list of
/// build numbers for that version, which is read here to show the
/// actual build number rather than just "latest" — more informative,
/// and it's still resolved to the same `.../latest/download` URL so a
/// slow-changing "latest" pointer can't drift from what's displayed.
fn purpur_builds(version: &str) -> io::Result<Vec<JarBuild>> {
    if !valid_version_string(version) {
        return Err(fail("bad version"));
    }
    let path = format!("/v2/purpur/{}", modrinth::percent_encode(version));
    let json = modrinth::get_json(PURPUR_HOST, &path, &[("User-Agent", PURPUR_USER_AGENT)])?;
    let latest_build = json
        .get("builds")
        .and_then(|b| b.get("latest"))
        .and_then(|v| v.as_str())
        .unwrap_or("latest")
        .to_string();

    let download_path = format!(
        "/v2/purpur/{}/latest/download",
        modrinth::percent_encode(version)
    );
    Ok(vec![JarBuild {
        label: format!("build {latest_build} (latest)"),
        channel: String::new(),
        download_url: format!("https://{PURPUR_HOST}{download_path}"),
        file_name: format!("purpur-{version}-{latest_build}.jar"),
    }])
}

// ---------------------------------------------------------------------
// Leaf — no dedicated API; read GitHub Releases directly
// ---------------------------------------------------------------------

fn leaf_versions() -> io::Result<Vec<JarVersion>> {
    let path = format!("/repos/{LEAF_REPO}/releases?per_page=100");
    let json = modrinth::get_json(
        GITHUB_API_HOST,
        &path,
        &[
            ("User-Agent", GITHUB_USER_AGENT),
            ("Accept", "application/vnd.github+json"),
        ],
    )?;
    let arr = json
        .as_array()
        .ok_or_else(|| fail("expected an array of Leaf releases"))?;

    let mut out = Vec::new();
    for release in arr {
        let Some(tag) = release.get("tag_name").and_then(|v| v.as_str()) else {
            continue;
        };
        // Skip a release with no usable jar asset rather than showing a
        // version the user can then fail to install.
        let has_jar = release
            .get("assets")
            .and_then(|a| a.as_array())
            .unwrap_or(&[])
            .iter()
            .any(|a| {
                a.get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n.to_ascii_lowercase().ends_with(".jar"))
                    .unwrap_or(false)
            });
        if !has_jar {
            continue;
        }
        let id = tag.strip_prefix("ver-").unwrap_or(tag).to_string();
        let prerelease = release
            .get("prerelease")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        out.push(JarVersion {
            label: if prerelease { format!("{id} (dev build)") } else { id.clone() },
            id,
        });
    }
    Ok(out)
}

fn leaf_builds(version: &str) -> io::Result<Vec<JarBuild>> {
    if !valid_version_string(version) {
        return Err(fail("bad version"));
    }
    let tag = format!("ver-{version}");
    let path = format!(
        "/repos/{LEAF_REPO}/releases/tags/{}",
        modrinth::percent_encode(&tag)
    );
    let json = modrinth::get_json(
        GITHUB_API_HOST,
        &path,
        &[
            ("User-Agent", GITHUB_USER_AGENT),
            ("Accept", "application/vnd.github+json"),
        ],
    )?;
    let assets = json
        .get("assets")
        .and_then(|a| a.as_array())
        .ok_or_else(|| fail("no assets on that Leaf release"))?;
    let jar = assets.iter().find(|a| {
        a.get("name")
            .and_then(|n| n.as_str())
            .map(|n| n.to_ascii_lowercase().ends_with(".jar"))
            .unwrap_or(false)
    });
    let Some(jar) = jar else {
        return Err(fail("that Leaf release has no .jar asset"));
    };
    let name = jar.get("name").and_then(|n| n.as_str()).unwrap_or("leaf.jar").to_string();
    let url = jar
        .get("browser_download_url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| fail("Leaf release asset has no download URL"))?
        .to_string();
    // The build counter is the trailing "-NN" in "leaf-<version>-NN.jar".
    let build_label = name
        .strip_suffix(".jar")
        .and_then(|s| s.rsplit_once('-'))
        .map(|(_, n)| format!("build {n}"))
        .unwrap_or_else(|| "latest".to_string());
    Ok(vec![JarBuild {
        label: build_label,
        channel: String::new(),
        download_url: url,
        file_name: name,
    }])
}

// ---------------------------------------------------------------------
// Vanilla — Mojang's public version manifest
// ---------------------------------------------------------------------

const MOJANG_META_HOST: &str = "piston-meta.mojang.com";
const MOJANG_USER_AGENT: &str = "mc-daemon-panel/1.0 (+https://minecraft.net)";

fn vanilla_versions() -> io::Result<Vec<JarVersion>> {
    let json = modrinth::get_json(
        MOJANG_META_HOST,
        "/mc/game/version_manifest_v2.json",
        &[("User-Agent", MOJANG_USER_AGENT)],
    )?;
    let arr = json
        .get("versions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| fail("no `versions` in Mojang's manifest"))?;
    Ok(arr
        .iter()
        .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("release"))
        .filter_map(|v| v.get("id").and_then(|i| i.as_str()))
        .map(|id| JarVersion {
            id: id.to_string(),
            label: id.to_string(),
        })
        .collect())
}

/// Vanilla has exactly one server jar per version — this looks it up via
/// the manifest's per-version metadata URL, then that version's own
/// `downloads.server.url`, and reports it as the sole "build".
fn vanilla_builds(version: &str) -> io::Result<Vec<JarBuild>> {
    if !valid_version_string(version) {
        return Err(fail("bad version"));
    }
    let manifest = modrinth::get_json(
        MOJANG_META_HOST,
        "/mc/game/version_manifest_v2.json",
        &[("User-Agent", MOJANG_USER_AGENT)],
    )?;
    let arr = manifest
        .get("versions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| fail("no `versions` in Mojang's manifest"))?;
    let entry = arr
        .iter()
        .find(|v| v.get("id").and_then(|i| i.as_str()) == Some(version))
        .ok_or_else(|| fail("unknown Vanilla version"))?;
    let meta_url = entry
        .get("url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| fail("no metadata URL for that version"))?;

    let rest = meta_url
        .strip_prefix("https://")
        .ok_or_else(|| fail("unexpected metadata URL from Mojang"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let version_json = modrinth::get_json(host, &format!("/{path}"), &[("User-Agent", MOJANG_USER_AGENT)])?;
    let server = version_json
        .get("downloads")
        .and_then(|d| d.get("server"))
        .ok_or_else(|| fail("this Vanilla version has no server jar (too old?)"))?;
    let url = server
        .get("url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| fail("no server jar URL for that version"))?
        .to_string();

    Ok(vec![JarBuild {
        label: "release".to_string(),
        channel: String::new(),
        download_url: url,
        file_name: format!("minecraft_server.{version}.jar"),
    }])
}

// ---------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------

/// Only characters that could plausibly appear in a real MC version or
/// Leaf tag — guards every value that gets interpolated into a URL path
/// or used as a folder/file name.
fn valid_version_string(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// Breaks a version string into numeric components for a best-effort
/// "newest first" sort across differently-shaped version strings
/// ("1.21.11", "26.3", "1.9"). Not used for anything but display order.
fn version_key(s: &str) -> Vec<u64> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

// ---------------------------------------------------------------------
// Download + stage for next launch
// ---------------------------------------------------------------------

/// Downloads `build`'s jar and stages it under `working_dir`'s
/// `STAGED_DIR`, ready to be picked up at the next launch (see
/// `take_staged` below, called from `main.rs::resolve_jar`). Staging
/// rather than swapping in immediately avoids clobbering a jar that may
/// currently be locked/running (same reasoning as `updates.rs`'s plugin
/// staging).
pub fn stage(working_dir: &Path, software: &str, version: &str, build: &JarBuild) -> io::Result<String> {
    if !valid_software(software) || !valid_version_string(version) {
        return Err(fail("bad software or version"));
    }
    let name = Path::new(&build.file_name)
        .file_name()
        .ok_or_else(|| fail("bad file name"))?;
    let staged_dir = working_dir.join(STAGED_DIR);
    fs::create_dir_all(&staged_dir)?;
    // Clear anything staged previously — only one jar waits at a time.
    for entry in fs::read_dir(&staged_dir).into_iter().flatten().flatten() {
        let _ = fs::remove_file(entry.path());
    }

    let bytes = modrinth::download_url(&build.download_url, modrinth::MAX_JAR_DOWNLOAD_BYTES)?;
    let temp = staged_dir.join("download.tmp");
    fs::write(&temp, &bytes)?;
    fs::rename(&temp, staged_dir.join(name))?;

    // Record which software/version this is, for display and so the
    // swap-in step can report what it installed.
    fs::write(
        staged_dir.join("source.txt"),
        format!("{software}\t{version}\t{}\n", build.label),
    )?;

    Ok(name.to_string_lossy().into_owned())
}

/// What's waiting to replace the running jar, if anything.
pub fn staged_info(working_dir: &Path) -> Option<(String, String, String, String)> {
    let dir = working_dir.join(STAGED_DIR);
    let jar = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("jar")))?;
    let file_name = jar.file_name()?.to_string_lossy().into_owned();
    let source = fs::read_to_string(dir.join("source.txt")).unwrap_or_default();
    let mut parts = source.trim().splitn(3, '\t');
    let software = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("").to_string();
    let build_label = parts.next().unwrap_or("").to_string();
    Some((file_name, software, version, build_label))
}

pub fn discard_staged(working_dir: &Path) {
    let _ = fs::remove_dir_all(working_dir.join(STAGED_DIR));
}

/// Called once, early, from `main.rs::resolve_jar` (before the server is
/// launched — never while it might be running, since this moves the
/// live jar aside). If a jar is staged, moves the current one into
/// `updates::OLD` (same folder plugin updates keep their replaced jars
/// in, so there's one obvious place to look for "what did this replace")
/// and puts the staged one in its place, returning its path so the
/// caller can point `-jar` at it. Returns `Ok(None)` when nothing is
/// staged, which is the overwhelmingly common case.
pub fn take_staged(working_dir: &Path, current_jar: Option<&Path>) -> io::Result<Option<PathBuf>> {
    let staged_dir = working_dir.join(STAGED_DIR);
    let Some(jar) = fs::read_dir(&staged_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("jar")))
    else {
        return Ok(None);
    };
    let name = jar
        .file_name()
        .ok_or_else(|| fail("bad staged file name"))?
        .to_os_string();

    if let Some(current) = current_jar {
        if current.is_file() {
            let old_dir = working_dir.join(crate::updates::OLD);
            fs::create_dir_all(&old_dir)?;
            // A same-named jar already in old/ (e.g. switching back and
            // forth between the same two builds) is overwritten rather
            // than erroring — this is a "last one wins" bin, not an
            // archive.
            let old_name = current
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("server-old.jar"));
            let _ = fs::remove_file(old_dir.join(&old_name));
            fs::rename(current, old_dir.join(&old_name))?;
        }
    }

    let target = working_dir.join(&name);
    fs::rename(&jar, &target)?;
    let _ = fs::remove_file(staged_dir.join("source.txt"));
    let _ = fs::remove_dir_all(&staged_dir);
    println!(
        "[mc-daemon] installed staged server jar: {}",
        target.display()
    );
    Ok(Some(target))
}
