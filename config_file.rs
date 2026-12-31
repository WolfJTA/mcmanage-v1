//! Everything the daemon remembers lives in mc-daemon.toml. This module
//! creates it, edits single settings in place, and imports older layouts.

use std::fs;
use std::io;
use std::path::Path;

/// A fresh config. A `# key = value` line is a setting that hasn't been
/// chosen yet; `set` fills it in right where it is, so nothing gets
/// duplicated further down.
pub const TEMPLATE: &str = r#"# mc-daemon settings. Each setting appears once; edit it here and restart.
# Lines starting with # are unset (you'll be asked, or the default applies).

# --- Server ---
# working_dir = "."
# command = "java -Xmx4G -Xms4G -jar auto nogui"
# jar = ''
# jvm.flags = "command"
# restart_on_crash = false
restart_delay_secs = 5

# --- Sleep (wake on join) ---
# sleep.enabled = false
# Port players connect to while the server is asleep:
sleep.port = 25565
# sleep.motd = "Server Offline\n§eJoin to start it up!"
# sleep.starting_message = "Server is starting up, try reconnecting in a few seconds!"

# --- Scheduled restarts ---
# schedule.restart_times = "04:00, 16:00"
# schedule.warning_secs = 60

# --- Web start button (no password: anyone who can reach the port can start the server) ---
# web.enabled = false
web.port = 1234

# --- Admin panel ---
# panel.enabled = false
# panel.port = 8081
# panel.password = ""

# --- Discord webhook (paste the URL to turn it on) ---
webhook.url = ""
webhook.username = ""

# --- Backups ---
# backups.enabled = false
# backups.every_hours = 6
# backups.keep = 5
# drive.enabled = false
# drive.keep = 2
# drive.delete_local_after_upload = false

# --- Plugins and world ---
# via.install = false
# chunky.auto = false
# chunky.width = 10000
# updates.enabled = false
# updates.every_hours = 3
# idle.wait_secs = 30

# Set once the starter server.properties question has been answered.
# tweaks.done = false
# Set any of these to apply it to server.properties at every start:
# tweaks.view_distance = 8
# tweaks.simulation_distance = 6
# tweaks.spawn_protection = 16
"#;

/// First line of the config older versions generated.
const OLD_HEADER: &str = "# mc-daemon config — generated automatically";

/// Removes one pair of surrounding quotes, if there is one.
pub fn unquote(value: &str) -> &str {
    let v = value.trim();
    for q in ['"', '\''] {
        if let Some(inner) = v.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner;
        }
    }
    v
}

/// `key = value` of a line that isn't commented out.
fn entry(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    line.split_once('=').map(|(k, v)| (k.trim(), v.trim()))
}

pub fn has(text: &str, key: &str) -> bool {
    text.lines().any(|l| entry(l).is_some_and(|(k, _)| k == key))
}

/// `text` with `key` set to `value` (written as given, so quote strings).
fn with(text: &str, key: &str, value: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    let new = format!("{key} = {value}");
    let active = lines.iter().rposition(|l| entry(l).is_some_and(|(k, _)| k == key));
    let commented = || {
        lines.iter().position(|l| {
            l.trim().strip_prefix('#').and_then(entry).is_some_and(|(k, _)| k == key)
        })
    };
    match active.or_else(commented) {
        Some(i) => lines[i] = new,
        None => lines.push(new),
    }
    lines.join("\n") + "\n"
}

/// Saves one setting. Returns false (after a warning) if it couldn't.
pub fn set(path: &Path, key: &str, value: &str) -> bool {
    let result = fs::read_to_string(path).and_then(|t| fs::write(path, with(&t, key, value)));
    if let Err(e) = &result {
        eprintln!("[mc-daemon] couldn't save {key} to {}: {e}", path.display());
    }
    result.is_ok()
}

pub fn get(path: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let value = text
        .lines()
        .filter_map(entry)
        .filter(|(k, _)| *k == key)
        .last()
        .map(|(_, v)| unquote(v).to_string());
    value.filter(|v| !v.is_empty())
}

/// Rewrites a config from the old layout into the new one, keeping every
/// value. The original is kept as mc-daemon.toml.old.
pub fn upgrade(path: &Path) -> io::Result<()> {
    let old = fs::read_to_string(path)?;
    if !old.trim_start_matches('\u{feff}').starts_with(OLD_HEADER) {
        return Ok(());
    }
    let mut new = TEMPLATE.to_string();
    for (key, value) in old.lines().filter_map(entry) {
        // No longer used.
        if key == "web.password" {
            continue;
        }
        // "n" typed at the old URL prompt was saved as the URL.
        let value = if key == "webhook.url" && !unquote(value).starts_with("http") {
            "\"\""
        } else {
            value
        };
        new = with(&new, key, value);
    }
    fs::write(path.with_extension("toml.old"), &old)?;
    fs::write(path, new)?;
    println!("[mc-daemon] tidied up mc-daemon.toml (your old one is in mc-daemon.toml.old).");
    Ok(())
}

/// Moves the answers from the old .mc-daemon-* files into the config and
/// deletes those files. A value already in the config wins.
pub fn import_state_files(path: &Path, working_dir: &Path) {
    for name in ["setup", "flags", "chunky", "tweaks", "idle"] {
        let file = working_dir.join(format!(".mc-daemon-{name}"));
        let Ok(saved) = fs::read_to_string(&file) else {
            continue;
        };
        let pairs = saved.lines().filter_map(entry);
        let found: Vec<(&str, String)> = match name {
            // Only recorded "already dealt with", so don't install again.
            "setup" => vec![("via.install", "false".into())],
            "tweaks" => vec![("tweaks.done", "true".into())],
            "flags" => {
                let flags: Vec<String> =
                    saved.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect();
                vec![("jvm.flags", flags_value(&flags))]
            }
            _ => pairs
                .filter_map(|(k, v)| {
                    let key = match k {
                        "auto" => "chunky.auto",
                        "width" => "chunky.width",
                        "backups" => "backups.enabled",
                        "every_hours" => "backups.every_hours",
                        "keep" => "backups.keep",
                        "updates" => "updates.enabled",
                        _ => return None,
                    };
                    Some((key, v.to_string()))
                })
                .collect(),
        };
        let mut moved = true;
        for (key, value) in found {
            let present = fs::read_to_string(path).is_ok_and(|t| has(&t, key));
            moved &= present || set(path, key, &value);
        }
        if moved {
            let _ = fs::remove_file(&file);
            println!("[mc-daemon] moved .mc-daemon-{name} into mc-daemon.toml.");
        }
    }
}

/// The `jvm.flags` value for a list of flags; "command" means none.
pub fn flags_value(flags: &[String]) -> String {
    if flags.is_empty() {
        return "\"command\"".to_string();
    }
    let joined: Vec<String> = flags
        .iter()
        .map(|f| if f.contains(char::is_whitespace) { format!("\"{f}\"") } else { f.clone() })
        .collect();
    format!("'{}'", joined.join(" "))
}
