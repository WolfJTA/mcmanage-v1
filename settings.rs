//! Reads and edits mc-daemon.toml for the panel's Settings tab.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Clone, Copy)]
enum Kind {
    Text,
    /// Never sent to the browser. Blank leaves it as it is.
    Secret,
    Bool,
    Number(u64, u64),
    Times,
}

use Kind::{Bool, Number, Secret, Text, Times};

const PORT: Kind = Number(1, 65535);

#[rustfmt::skip]
const FIELDS: &[(&str, &str, Kind, &str)] = &[
    ("Server", "working_dir", Text, "Server folder"),
    ("Server", "command", Text, "Start command (blank finds the jar)"),
    ("Server", "jvm.flags", Text, "JVM flags (\"command\" keeps those above)"),
    ("Restarts", "restart_on_crash", Bool, "Restart after a crash"),
    ("Restarts", "restart_delay_secs", Number(0, 86_400), "Seconds before relaunching"),
    ("Restarts", "schedule.restart_times", Times, "Daily restart times (HH:MM, comma separated)"),
    ("Restarts", "schedule.warning_secs", Number(0, 3600), "Warning seconds"),
    ("Idle jobs", "idle.wait_secs", Number(15, 86_400), "Seconds empty before jobs start"),
    ("Idle jobs", "updates.enabled", Bool, "Update plugins"),
    ("Idle jobs", "updates.every_hours", Number(1, 720), "Hours between update checks"),
    // backups.* and drive.* used to live here, but now have their own
    // dedicated panel tab (see panel.rs's Backups tab and its
    // /api/backups/settings endpoint) alongside account linking, rather
    // than sitting in the generic key/value Settings form — so they're
    // no longer listed in FIELDS. `read`/`save` below are still generic
    // and still used by the Backups tab's settings sub-form (see
    // BACKUP_FIELDS below), just against a separate, smaller field list.
    ("Idle jobs", "chunky.auto", Bool, "Pre-generate with Chunky"),
    ("Idle jobs", "chunky.width", Number(100, 100_000), "Chunky width in blocks"),
    ("World", "via.install", Bool, "Install ViaVersion and ViaBackwards"),
    ("World", "tweaks.view_distance", Number(2, 32), "View distance"),
    ("World", "tweaks.simulation_distance", Number(2, 32), "Simulation distance"),
    ("World", "tweaks.spawn_protection", Number(0, 32), "Spawn protection"),
    ("Sleep mode", "sleep.enabled", Bool, "Wake on join"),
    ("Sleep mode", "sleep.port", PORT, "Port"),
    ("Sleep mode", "sleep.motd", Text, "Server list message"),
    ("Sleep mode", "sleep.starting_message", Text, "Message while starting"),
    ("Start page", "web.enabled", Bool, "Enabled"),
    ("Start page", "web.port", PORT, "Port"),
    ("Start page", "web.password", Secret, "Password"),
    ("Admin panel", "panel.enabled", Bool, "Enabled (off removes this page)"),
    ("Admin panel", "panel.port", PORT, "Port"),
    ("Admin panel", "panel.password", Secret, "Password"),
    ("Discord", "webhook.url", Secret, "Webhook URL (type none to remove)"),
    ("Discord", "webhook.username", Text, "Name shown on messages"),
];

/// Backup/Drive settings, shown on the panel's own Backups tab (see
/// panel.rs) rather than the generic Settings tab — kept as a separate,
/// smaller field list so that tab's settings sub-form can sit next to
/// account linking/unlinking without also dragging in every other
/// config key. `drive.enabled`/`drive.keep`/`drive.delete_local_after_upload`
/// apply to every linked Drive account alike — there is deliberately no
/// per-account override (see drive::upload_all's doc comment).
#[rustfmt::skip]
const BACKUP_FIELDS: &[(&str, &str, Kind, &str)] = &[
    ("Local backups", "backups.enabled", Bool, "Back up the world"),
    ("Local backups", "backups.every_hours", Number(1, 720), "Hours between backups"),
    ("Local backups", "backups.keep", Number(1, 100), "Backups to keep locally"),
    ("Google Drive", "drive.enabled", Bool, "Upload backups to Google Drive"),
    ("Google Drive", "drive.keep", Number(1, 1000), "Backups to keep per account on Drive"),
    ("Google Drive", "drive.delete_local_after_upload", Bool, "Delete local copy once every linked account has it"),
];

/// The key and value of a line that is in effect.
fn entry(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim().trim_matches('"')))
}

pub fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Every field with its current value, as JSON.
pub fn read(path: &Path) -> Result<String, String> {
    read_fields(path, FIELDS)
}

/// Same as `read`, but against `BACKUP_FIELDS` — used by the panel's
/// Backups tab instead of the generic Settings tab.
pub fn read_backup(path: &Path) -> Result<String, String> {
    read_fields(path, BACKUP_FIELDS)
}

fn read_fields(path: &Path, fields: &[(&str, &str, Kind, &str)]) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let current: HashMap<&str, &str> = text.lines().filter_map(entry).collect();
    let items: Vec<String> = fields
        .iter()
        .map(|(group, key, kind, label)| {
            let set = current.get(key).copied().unwrap_or("");
            let (kind, value) = match kind {
                Bool => ("bool", set.to_ascii_lowercase()),
                Secret => ("secret", String::new()),
                _ => ("text", set.to_string()),
            };
            format!(
                "{{\"group\":{},\"key\":{},\"label\":{},\"kind\":\"{kind}\",\"value\":{},\"set\":{}}}",
                quote(group),
                quote(key),
                quote(label),
                quote(&value),
                !set.is_empty()
            )
        })
        .collect();
    Ok(format!("{{\"fields\":[{}]}}", items.join(",")))
}

fn check(kind: Kind, value: &str) -> bool {
    match kind {
        Bool => value == "true" || value == "false",
        Number(min, max) => value.parse().is_ok_and(|n: u64| (min..=max).contains(&n)),
        Times => value.split(',').all(|t| crate::schedule::parse_time(t.trim()).is_some()),
        // The config parser trims quotes from both ends.
        Text | Secret => !value.starts_with('"') && !value.ends_with('"'),
    }
}

/// `changes` is one `key=value` per line, holding only what was edited.
/// A blank value removes the setting. Nothing is written if any is bad.
pub fn save(path: &Path, changes: &str) -> Result<(), String> {
    save_fields(path, changes, FIELDS)
}

/// Same as `save`, but against `BACKUP_FIELDS` — used by the panel's
/// Backups tab instead of the generic Settings tab.
pub fn save_backup(path: &Path, changes: &str) -> Result<(), String> {
    save_fields(path, changes, BACKUP_FIELDS)
}

fn save_fields(path: &Path, changes: &str, fields: &[(&str, &str, Kind, &str)]) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text.lines().map(String::from).collect();

    for change in changes.lines() {
        let Some((key, value)) = change.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let Some((_, key, kind, label)) = fields.iter().find(|f| f.1 == key) else {
            return Err(format!("unknown setting: {key}"));
        };
        let value = match kind {
            Secret if value.is_empty() => continue,
            Secret if *key == "webhook.url" && value == "none" => "",
            _ => value,
        };
        if !value.is_empty() && !check(*kind, value) {
            return Err(format!("invalid value for {label}"));
        }

        let mine = |l: &String| entry(l).is_some_and(|(k, _)| k == *key);
        let at = lines.iter().position(mine).or_else(|| {
            // Take the place of the commented-out example.
            lines.iter().position(|l| {
                l.trim().strip_prefix('#').and_then(entry).is_some_and(|(k, _)| k == *key)
            })
        });
        let new = match kind {
            _ if value.is_empty() => None,
            Bool | Number(..) => Some(format!("{key} = {value}")),
            _ if *key == "command" => Some(format!("{key} = {value}")),
            _ => Some(format!("{key} = \"{value}\"")),
        };
        match (at, new) {
            (Some(i), Some(new)) => {
                lines[i] = new;
                // A later duplicate would override this one.
                let mut n = 0;
                lines.retain(|l| {
                    n += 1;
                    n - 1 <= i || !mine(l)
                });
            }
            (None, Some(new)) => lines.push(new),
            (_, None) => lines.retain(|l| !mine(l)),
        }
    }

    let temp = path.with_extension("toml.tmp");
    fs::write(&temp, lines.join(newline) + newline).map_err(|e| e.to_string())?;
    fs::rename(&temp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edits_keep_comments_and_secrets() {
        let p = std::env::temp_dir().join("mcd-settings.toml");
        fs::write(&p, "# hi\nweb.password = \"a\"\n# restart_delay_secs = 5\nsleep.motd = \"x\\n§e\"\n").unwrap();
        save(&p, "web.password=\nrestart_delay_secs=3\n").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "# hi\nweb.password = \"a\"\nrestart_delay_secs = 3\nsleep.motd = \"x\\n§e\"\n");
        assert!(save(&p, "restart_delay_secs=999999\n").is_err());
        assert!(!read(&p).unwrap().contains("\"a\""));
        save(&p, "restart_delay_secs=\n").unwrap();
        assert!(!fs::read_to_string(&p).unwrap().contains("restart_delay_secs"));
    }

    #[test]
    fn backup_fields_are_separate_from_generic_fields() {
        let p = std::env::temp_dir().join("mcd-settings-backup.toml");
        fs::write(&p, "# hi\n").unwrap();
        save_backup(&p, "backups.enabled=true\nbackups.keep=3\ndrive.keep=10\n").unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("backups.enabled = true"));
        assert!(text.contains("backups.keep = 3"));
        assert!(text.contains("drive.keep = 10"));
        // A key that only exists in the generic FIELDS table is unknown here.
        assert!(save_backup(&p, "web.password=x\n").is_err());
        let json = read_backup(&p).unwrap();
        assert!(json.contains("\"backups.keep\""));
        assert!(!json.contains("\"web.password\""));
    }
}