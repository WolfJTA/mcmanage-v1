//! Questions asked once, the first time the daemon is run for a server.

use crate::{backup, config_file, drive, modrinth, updates};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::Command;

/// Jar names that mean "takes Bukkit plugins".
const BUKKIT_FAMILY: &[&str] = &[
    "paper", "purpur", "leaf", "spigot", "bukkit", "craftbukkit", "folia", "pufferfish", "leaves",
];

/// The settings in mc-daemon.toml. A question is only asked while its
/// setting is missing, and the answer is saved there.
pub struct Options(HashMap<String, String>);

impl Options {
    pub fn load(config_path: &Path) -> Options {
        let text = fs::read_to_string(config_path).unwrap_or_default();
        Options(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.starts_with('#'))
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.trim().to_string(), config_file::unquote(v).to_string()))
                .filter(|(_, v)| !v.is_empty())
                .collect(),
        )
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.get(key).map(|v| v.eq_ignore_ascii_case("true"))
    }

    fn number(&self, key: &str, min: u64, max: u64) -> Option<u64> {
        let value = self.get(key)?;
        let number = value.parse().ok().filter(|n| (min..=max).contains(n));
        if number.is_none() {
            eprintln!("[mc-daemon] ignoring {key} = {value} (expected {min} to {max})");
        }
        number
    }
}

struct Server {
    software: String,
    mc_version: Option<String>,
}

/// Call before the stdin forwarder thread starts, so answers can be read
/// here. `args` is the launch command, after the jar has been located.
pub fn first_run(config_path: &Path, working_dir: &Path, args: &[String], options: &Options) {
    let wanted = options.flag("via.install");
    let plugins = working_dir.join("plugins");
    let installed = has_plugin(&plugins, "viaversion") && has_plugin(&plugins, "viabackwards");
    if wanted == Some(false) || (wanted == Some(true) && installed) {
        return;
    }
    // No `-jar`, or a jar that isn't there: try again next start.
    let Some(jar) = args.iter().position(|a| a == "-jar").and_then(|i| args.get(i + 1)) else {
        return;
    };
    let jar = working_dir.join(jar);
    if !jar.is_file() {
        return;
    }

    let Some(server) = detect(&jar, working_dir) else {
        println!("[mc-daemon] not a recognised Paper/Spigot/Bukkit server, skipping plugin setup.");
        config_file::set(config_path, "via.install", "false");
        return;
    };
    ask_via(config_path, working_dir, server, wanted);
}

fn ask_via(config_path: &Path, working_dir: &Path, server: Server, wanted: Option<bool>) {
    if wanted.is_none() {
        println!("[mc-daemon] detected a {} server.", server.software);
        println!("Would you like to download ViaVersion and ViaBackwards?");
        println!("These plugins let other version players join your world. (y/n)");
        let Some(yes) = ask_yes_no() else {
            return; // no console to answer from
        };
        config_file::set(config_path, "via.install", &yes.to_string());
        if !yes {
            return;
        }
    }

    let mc_version = match server.mc_version {
        Some(v) => v,
        None => {
            println!("Which Minecraft version is this server? (e.g. 1.21.4)");
            match read_answer() {
                Some(v) if !v.is_empty() => v,
                _ => return,
            }
        }
    };

    let plugins = working_dir.join("plugins");
    for slug in ["viaversion", "viabackwards"] {
        match install(&plugins, slug, &server.software, &mc_version) {
            Ok(message) => println!("[mc-daemon] {message}"),
            Err(e) => eprintln!("[mc-daemon] couldn't install {slug}: {e}"),
        }
    }
}

/// One line as typed (JVM flags are case-sensitive). None = no console.
fn read_line() -> Option<String> {
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

fn read_answer() -> Option<String> {
    read_line().map(|l| l.to_ascii_lowercase())
}

fn ask_yes_no() -> Option<bool> {
    loop {
        match read_answer()?.as_str() {
            "y" | "yes" | "true" | "t" => return Some(true),
            "n" | "no" | "false" | "f" => return Some(false),
            _ => println!("Please answer y or n."),
        }
    }
}

/// https://docs.papermc.io/paper/aikars-flags
const AIKAR_COMMON: &str = "-XX:+UseG1GC -XX:+ParallelRefProcEnabled -XX:MaxGCPauseMillis=200 \
    -XX:+UnlockExperimentalVMOptions -XX:+DisableExplicitGC -XX:+AlwaysPreTouch \
    -XX:G1HeapWastePercent=5 -XX:G1MixedGCCountTarget=4 -XX:G1MixedGCLiveThresholdPercent=90 \
    -XX:G1RSetUpdatingPauseTimePercent=5 -XX:SurvivorRatio=32 -XX:+PerfDisableSharedMem \
    -XX:MaxTenuringThreshold=1 -Dusing.aikars.flags=https://mcflags.emc.gs -Daikars.new.flags=true";
const AIKAR_UP_TO_12G: &str = "-XX:G1NewSizePercent=30 -XX:G1MaxNewSizePercent=40 \
    -XX:G1HeapRegionSize=8M -XX:G1ReservePercent=20 -XX:InitiatingHeapOccupancyPercent=15";
const AIKAR_OVER_12G: &str = "-XX:G1NewSizePercent=40 -XX:G1MaxNewSizePercent=50 \
    -XX:G1HeapRegionSize=16M -XX:G1ReservePercent=15 -XX:InitiatingHeapOccupancyPercent=20";

/// Asks about JVM flags if that hasn't been settled yet, then puts the
/// saved ones in front of `-jar` in `args`, replacing what was there.
pub fn jvm_flags(
    config_path: &Path,
    working_dir: &Path,
    program: &str,
    args: &mut Vec<String>,
    options: &Options,
) {
    let is_java = Path::new(program)
        .file_stem()
        .and_then(|n| n.to_str())
        .map(|n| n.eq_ignore_ascii_case("java") || n.eq_ignore_ascii_case("javaw"))
        .unwrap_or(false);
    let Some(jar_pos) = args.iter().position(|a| a == "-jar") else {
        return;
    };
    if !is_java {
        return;
    }

    // "command" keeps the flags in `command`; anything else replaces them.
    if let Some(value) = options.get("jvm.flags") {
        if !value.eq_ignore_ascii_case("command") {
            let flags = crate::split_command_line(value);
            match check_flags(working_dir, program, &flags) {
                Ok(()) => {
                    args.splice(..jar_pos, flags);
                }
                Err(e) => eprintln!("[mc-daemon] ignoring jvm.flags:\n{e}"),
            }
        }
        return;
    }

    let Some(flags) = ask_flags(working_dir, program, &args[..jar_pos]) else {
        return; // not answered, ask again next start
    };
    config_file::set(config_path, "jvm.flags", &config_file::flags_value(&flags));
    if !flags.is_empty() {
        args.splice(..jar_pos, flags);
    }
}

fn ask_flags(working_dir: &Path, program: &str, current: &[String]) -> Option<Vec<String>> {
    loop {
        println!("Use Aikar's flags, or your own? (aikar/own)");
        match read_answer()?.as_str() {
            "aikar" | "aikars" | "aikar's" | "a" => return ask_aikar(working_dir, program, current),
            "own" | "o" => return ask_own(working_dir, program),
            _ => println!("Please answer aikar or own."),
        }
    }
}

fn ask_aikar(working_dir: &Path, program: &str, current: &[String]) -> Option<Vec<String>> {
    let default = current.iter().find_map(|a| a.strip_prefix("-Xmx"));
    loop {
        match default {
            Some(d) => println!("How much memory? (e.g. 6G, or enter for {d})"),
            None => println!("How much memory? (e.g. 6G)"),
        }
        let typed = read_line()?;
        let memory = match default {
            Some(d) if typed.is_empty() => d.to_string(),
            _ => typed,
        };
        let Some(mb) = memory_mb(&memory) else {
            println!("Write it as a whole number followed by G or M.");
            continue;
        };
        let extra = if mb > 12 * 1024 { AIKAR_OVER_12G } else { AIKAR_UP_TO_12G };
        let mut flags = vec![format!("-Xms{memory}"), format!("-Xmx{memory}")];
        flags.extend(AIKAR_COMMON.split_whitespace().map(String::from));
        flags.extend(extra.split_whitespace().map(String::from));
        match check_flags(working_dir, program, &flags) {
            Ok(()) => return Some(flags),
            Err(e) => println!("Java rejected that:\n{e}"),
        }
    }
}

fn ask_own(working_dir: &Path, program: &str) -> Option<Vec<String>> {
    loop {
        println!("Type your JVM flags on one line (e.g. -Xms4G -Xmx4G),");
        println!("or press enter to keep the ones already in `command`.");
        let flags = crate::split_command_line(&read_line()?);
        if flags.is_empty() {
            return Some(flags);
        }
        match check_flags(working_dir, program, &flags) {
            Ok(()) => return Some(flags),
            Err(e) => println!("Not accepted:\n{e}"),
        }
    }
}

fn memory_mb(s: &str) -> Option<u64> {
    let unit = s.chars().last()?;
    let number: u64 = s[..s.len() - unit.len_utf8()].parse().ok()?;
    match unit.to_ascii_uppercase() {
        'G' => number.checked_mul(1024),
        'M' => Some(number),
        _ => None,
    }
    .filter(|&mb| mb > 0)
}

/// Lets Java itself judge the flags: it refuses to start on an unknown
/// option or a bad value.
fn check_flags(working_dir: &Path, program: &str, flags: &[String]) -> Result<(), String> {
    // Things Java would accept that would stop the server launching, or
    // switch this check off.
    const BANNED: &[&str] = &[
        "-jar", "-cp", "-classpath", "-m", "-version", "--version", "-help", "--help", "-h", "-?",
        "-X", "--dry-run", "-XX:+IgnoreUnrecognizedVMOptions",
    ];
    for flag in flags {
        if !flag.starts_with('-') {
            return Err(format!(
                "\"{flag}\" isn't a flag. Flags start with -, and values are joined with =."
            ));
        }
        if BANNED.contains(&flag.as_str()) {
            return Err(format!("\"{flag}\" isn't allowed here."));
        }
    }
    let output = Command::new(program)
        .args(flags)
        .arg("-version")
        .current_dir(working_dir)
        .output()
        .map_err(|e| format!("couldn't run {program} to check the flags: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Asks about Chunky once. Returns the radius to pre-generate if it
/// should run automatically while the server is empty.
pub fn chunky(config_path: &Path, working_dir: &Path, args: &[String], options: &Options) -> Option<u64> {
    let wanted = options.flag("chunky.auto");
    if wanted.is_none() {
        let (auto, width) = ask_chunky(working_dir, args)?;
        config_file::set(config_path, "chunky.auto", &auto.to_string());
        if let Some(width) = width {
            config_file::set(config_path, "chunky.width", &width.to_string());
        }
        return width.filter(|_| auto).map(|w| w / 2);
    }
    if wanted == Some(false) {
        return None;
    }
    let width = options.number("chunky.width", 100, 100_000).unwrap_or(10_000);
    // Turned on in the config, so Chunky may not have been installed yet.
    let plugins = working_dir.join("plugins");
    if !has_plugin(&plugins, "chunky") {
        let jar = args.iter().position(|a| a == "-jar").and_then(|i| args.get(i + 1))?;
        let server = detect(&working_dir.join(jar), working_dir)?;
        match install(&plugins, "chunky", &server.software, &server.mc_version?) {
            Ok(message) => println!("[mc-daemon] {message}"),
            Err(e) => eprintln!("[mc-daemon] couldn't install chunky: {e}"),
        }
    }
    Some(width / 2)
}

/// None = not settled, ask again next start.
fn ask_chunky(working_dir: &Path, args: &[String]) -> Option<(bool, Option<u64>)> {
    let jar = args.iter().position(|a| a == "-jar").and_then(|i| args.get(i + 1))?;
    let jar = working_dir.join(jar);
    if !jar.is_file() {
        return None;
    }
    let server = detect(&jar, working_dir)?;

    println!("Would you like to install Chunky? (y/n)");
    println!("Chunky generates the world ahead of time, so players exploring don't cause lag");
    println!("while new terrain is made. It uses a lot of CPU while running, and disk space.");
    if !ask_yes_no()? {
        return Some((false, None));
    }

    println!("How wide should the pre-generated world be, in blocks?");
    println!("(e.g. 10000 for a 10,000 x 10,000 square)");
    let width = loop {
        match read_line()?.parse::<u64>() {
            Ok(w) if (100..=100_000).contains(&w) => break w,
            _ => println!("Please type a whole number from 100 to 100000."),
        }
    };

    println!("Should Chunky start by itself when no players are online,");
    println!("and pause when someone joins? (y/n)");
    let auto = ask_yes_no()?;

    let mc_version = match server.mc_version {
        Some(v) => v,
        None => {
            println!("Which Minecraft version is this server? (e.g. 1.21.4)");
            read_answer().filter(|v| !v.is_empty())?
        }
    };
    match install(&working_dir.join("plugins"), "chunky", &server.software, &mc_version) {
        Ok(message) => println!("[mc-daemon] {message}"),
        Err(e) => {
            eprintln!("[mc-daemon] couldn't install chunky: {e}");
            return None;
        }
    }
    if !auto {
        println!("To generate it yourself, type this here once the server is up:");
        println!("  chunky start world square 0 0 {}", width / 2);
    }
    Some((auto, Some(width)))
}

/// Asks about restarts if mc-daemon.toml says nothing about them, and
/// adds the answers to it. Call before the config is loaded.
pub fn restarts(config_path: &Path) {
    let Ok(text) = fs::read_to_string(config_path) else {
        return;
    };
    if config_file::has(&text, "restart_on_crash") {
        return;
    }
    println!("Restart the server automatically if it crashes? (y/n)");
    let Some(on_crash) = ask_yes_no() else {
        return;
    };
    config_file::set(config_path, "restart_on_crash", &on_crash.to_string());
    if !config_file::has(&text, "schedule.warning_secs") {
        println!("How many seconds of warning before a scheduled restart? (enter for 60)");
        if let Some(secs) = ask_number(60, 0, 3600) {
            config_file::set(config_path, "schedule.warning_secs", &secs.to_string());
        }
    }
}

/// Offered when the question is answered with just enter.
const DEFAULT_MOTD: &str = "Server Offline\\n§eJoin to start it up!";
const DEFAULT_STARTING: &str =
    "Thanks for joining! The server will start up shortly :) Estimated time: ~1 minute";

/// Asks about the other optional features whose settings are still
/// missing. Each answer is saved straight away. Ports and the Discord
/// webhook aren't asked; they're only edited in the TOML. Call before
/// `Config::load`.
pub fn all_options(config_path: &Path) {
    let Ok(text) = fs::read_to_string(config_path) else {
        return;
    };
    let has = |key: &str| config_file::has(&text, key);
    // A sub-question is asked when its feature is on (just now, or already
    // in the file) and its own key is still missing.
    let on = |key: &str| config_file::get(config_path, key).is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let save = |key: &str, value: &str| {
        config_file::set(config_path, key, value);
    };

    if !has("sleep.enabled") {
        println!("Let the server sleep and wake on join, instead of always running? (y/n)");
        let Some(yes) = ask_yes_no() else {
            return;
        };
        save("sleep.enabled", &yes.to_string());
    }
    if on("sleep.enabled") {
        // Written without settings::quote: the loader only strips the outer
        // quotes and turns a typed \n into a new line.
        for (key, question, default) in [
            ("sleep.motd", "Server list message while asleep? (\\n starts a new line)", DEFAULT_MOTD),
            ("sleep.starting_message", "Message for the player who wakes the server?", DEFAULT_STARTING),
        ] {
            if has(key) {
                continue;
            }
            println!("{question}");
            println!("(enter for: {default})");
            let Some(typed) = read_line() else {
                return;
            };
            let value = if typed.is_empty() { default } else { typed.as_str() };
            save(key, &format!("\"{value}\""));
        }
    }

    for (name, label, default_port) in [
        ("web", "web \"start button\" page", None),
        ("panel", "admin panel (console + file editor)", Some(8081)),
    ] {
        let enabled = format!("{name}.enabled");
        if !has(&enabled) {
            println!("Enable the {label}? (y/n)");
            let Some(yes) = ask_yes_no() else {
                return;
            };
            save(&enabled, &yes.to_string());
        }
        if !on(&enabled) {
            continue;
        }
        // The web page has no password and its port is TOML-only.
        let Some(default_port) = default_port else {
            continue;
        };
        if !has(&format!("{name}.port")) {
            println!("Port for the {label}? (enter for {default_port})");
            let Some(port) = ask_number(default_port, 1, 65535) else {
                return;
            };
            save(&format!("{name}.port"), &port.to_string());
        }
        if !has(&format!("{name}.password")) {
            // No default: an empty password turns the feature off, and a
            // built-in one would be the same on every install.
            let password = loop {
                println!("Password for the {label}?");
                match read_line() {
                    Some(p) if !p.is_empty() => break p,
                    Some(_) => println!("A password is required."),
                    None => return,
                }
            };
            save(&format!("{name}.password"), &crate::settings::quote(&password));
        }
    }

    if !has("schedule.restart_times") {
        println!("Daily restart times, as HH:MM separated by commas?");
        println!("(enter for 00:00, or \"none\" for no scheduled restarts)");
        let times = loop {
            let Some(typed) = read_line() else {
                return;
            };
            if typed.is_empty() {
                break "00:00".to_string();
            }
            if typed.eq_ignore_ascii_case("none") {
                break String::new();
            }
            if typed.split(',').all(|t| crate::schedule::parse_time(t.trim()).is_some()) {
                break typed;
            }
            println!("Please write times like 00:00 or 04:00, 16:00.");
        };
        save("schedule.restart_times", &format!("\"{times}\""));
    }
}

/// Asks about Google Drive once local backups are on, since there is
/// nothing to upload without them, and offers to link an account.
pub fn google_drive(config_path: &Path, working_dir: &Path, backups_on: bool) -> Option<crate::DriveConfig> {
    if backups_on && Options::load(config_path).flag("drive.enabled").is_none() {
        ask_drive(config_path, working_dir);
    }
    let options = Options::load(config_path);
    let enabled = options.flag("drive.enabled") == Some(true);
    if enabled && backups_on && drive::linked_accounts(working_dir).is_empty() {
        println!("[mc-daemon] WARNING: no Google Drive account is linked, so nothing is being");
        println!("[mc-daemon] uploaded to Drive. Type /link once startup finishes.");
    }
    enabled.then(|| crate::DriveConfig {
        keep: options.number("drive.keep", 1, 1000).unwrap_or(10) as usize,
        delete_local_after_upload: options.flag("drive.delete_local_after_upload") == Some(true),
    })
}

fn ask_drive(config_path: &Path, working_dir: &Path) {
    let save = |key: &str, value: String| {
        config_file::set(config_path, key, &value);
    };
    println!("Upload backups to Google Drive? (y/n)");
    println!("This only works once a Google Drive account is linked.");
    let Some(yes) = ask_yes_no() else {
        return;
    };
    save("drive.enabled", yes.to_string());
    if !yes {
        return;
    }
    println!("How many backups to keep per linked account on Drive? (enter for 2)");
    let Some(keep) = ask_number(2, 1, 1000) else {
        return;
    };
    save("drive.keep", keep.to_string());
    println!("Delete the local backup once every linked account has it? (y/n)");
    let Some(delete_local) = ask_yes_no() else {
        return;
    };
    save("drive.delete_local_after_upload", delete_local.to_string());

    if !drive::linked_accounts(working_dir).is_empty() {
        return;
    }
    println!("Link a Google Drive account now? (y/n)");
    println!("Without a linked account, NOTHING is uploaded to Google Drive.");
    if ask_yes_no() == Some(true) {
        link_drive(working_dir);
    }
}

/// Walks through linking during setup. Failing or skipping is fine: the
/// caller warns, and /link still works later.
fn link_drive(working_dir: &Path) {
    let mut handle = match drive::start_link() {
        Ok(handle) => handle,
        Err(e) => {
            eprintln!("[mc-daemon] couldn't start linking Google Drive: {e}");
            return;
        }
    };
    println!("[mc-daemon]   1. On any device, go to: {}", handle.verification_url);
    println!("[mc-daemon]   2. Enter this code: {}", handle.user_code);
    loop {
        println!("Press enter once you've approved it (or type skip).");
        match read_answer() {
            Some(a) if a != "skip" => {}
            _ => return,
        }
        // Google can take a few seconds to report the approval.
        for _ in 0..20 {
            match drive::poll_link(working_dir, &mut handle) {
                drive::LinkPoll::Pending => std::thread::sleep(std::time::Duration::from_millis(500)),
                drive::LinkPoll::Linked { email } => {
                    println!("[mc-daemon] linked Google Drive account: {email}");
                    return;
                }
                drive::LinkPoll::Denied => return eprintln!("[mc-daemon] Google Drive link was denied."),
                drive::LinkPoll::Expired => return eprintln!("[mc-daemon] that code expired."),
                drive::LinkPoll::Error(e) => return eprintln!("[mc-daemon] couldn't link Google Drive: {e}"),
            }
        }
        println!("[mc-daemon] not approved yet.");
    }
}

/// Shown after the last first-time question, and waits so it gets read.
pub fn toml_note(config_path: &Path) {
    println!();
    println!("[mc-daemon] Ports (sleep.port, web.port) and Discord webhooks (webhook.url) use");
    println!("[mc-daemon] defaults / stay off. To change them, edit {}", config_path.display());
    println!("Press enter to continue.");
    let _ = read_line();
}

fn ask_number(default: u64, min: u64, max: u64) -> Option<u64> {
    loop {
        let typed = read_line()?;
        if typed.is_empty() {
            return Some(default);
        }
        match typed.parse() {
            Ok(n) if (min..=max).contains(&n) => return Some(n),
            _ => println!("Please type a whole number from {min} to {max}."),
        }
    }
}

const TWEAKS: &[(&str, &str)] = &[
    ("view-distance", "8"),
    ("simulation-distance", "6"),
    ("spawn-protection", "16"),
];

/// Settings named in the config are applied at every start. Otherwise the
/// defaults are offered once. `online-mode` is never changed: flipping it
/// on an existing world changes every player's UUID.
pub fn tweaks(config_path: &Path, working_dir: &Path, options: &Options) {
    let chosen: Vec<(&str, String)> = TWEAKS
        .iter()
        .filter_map(|(key, _)| {
            let name = format!("tweaks.{}", key.replace('-', "_"));
            Some((*key, options.number(&name, 0, 32)?.to_string()))
        })
        .collect();
    if !chosen.is_empty() {
        if let Err(e) = set_properties(working_dir, &chosen) {
            eprintln!("[mc-daemon] couldn't update server.properties: {e}");
        }
        return;
    }

    if options.flag("tweaks.done") == Some(true) {
        return;
    }
    println!("Apply these starter settings to server.properties? (y/n)");
    for (key, value) in TWEAKS {
        println!("  {key}={value}");
    }
    let Some(yes) = ask_yes_no() else {
        return;
    };
    if yes {
        let defaults: Vec<(&str, String)> =
            TWEAKS.iter().map(|(k, v)| (*k, v.to_string())).collect();
        if let Err(e) = set_properties(working_dir, &defaults) {
            eprintln!("[mc-daemon] couldn't update server.properties: {e}");
            return;
        }
    }
    config_file::set(config_path, "tweaks.done", "true");
}

fn set_properties(working_dir: &Path, settings: &[(&str, String)]) -> io::Result<()> {
    let path = working_dir.join("server.properties");
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        // Fine before the first boot: the server fills in the rest.
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    if settings.iter().all(|(k, v)| {
        let line = format!("{k}={v}");
        text.lines().any(|l| l.trim() == line)
    }) {
        return Ok(());
    }
    let mut lines: Vec<String> = text
        .lines()
        .filter(|l| {
            !l.split_once('=')
                .is_some_and(|(k, _)| settings.iter().any(|(key, _)| k.trim() == *key))
        })
        .map(String::from)
        .collect();
    lines.extend(settings.iter().map(|(k, v)| format!("{k}={v}")));
    let original = working_dir.join("server.properties.before-mc-daemon");
    if !text.is_empty() && !original.exists() {
        fs::write(original, &text)?;
    }
    fs::write(path, lines.join("\n") + "\n")
}

/// What the idle thread should do besides Chunky.
pub fn idle(
    config_path: &Path,
    working_dir: &Path,
    args: &[String],
) -> (Option<backup::Settings>, Option<updates::Server>) {
    ask_idle(config_path);
    let options = Options::load(config_path);
    let number = |key: &str, default: u64, max: u64| options.number(key, 1, max).unwrap_or(default);
    let backups = (options.flag("backups.enabled") == Some(true)).then(|| backup::Settings {
        every_hours: number("backups.every_hours", 6, 720),
        keep: number("backups.keep", 5, 100) as usize,
        // Filled in by main.rs via setup::drive_settings().
        drive: None,
    });
    let server = (options.flag("updates.enabled") == Some(true))
        .then(|| server_info(working_dir, args))
        .flatten();
    (backups, server)
}

/// Builds the `drive::Settings` to use for backups from the config's
/// `drive.enabled`/`drive.keep`/`drive.delete_local_after_upload`
/// values. Unlike the old blocking `ensure_drive_linked`, this never
/// walks the user through linking an account — that now happens
/// entirely through the console's `/link` command or the admin panel's
/// Backups tab, neither of which blocks daemon startup. With
/// `drive.enabled=true` but no account linked yet, `drive::upload_all`
/// simply has nothing to upload to (see its own doc comment) until one
/// is linked; nothing here needs to know or wait for that.
pub fn drive_settings(config: &crate::DriveConfig) -> drive::Settings {
    drive::Settings {
        keep: config.keep,
        delete_local_after_upload: config.delete_local_after_upload,
    }
}

/// What an update check needs to know about the server.
pub fn server_info(working_dir: &Path, args: &[String]) -> Option<updates::Server> {
    let jar = args.iter().position(|a| a == "-jar").and_then(|i| args.get(i + 1))?;
    let server = detect(&working_dir.join(jar), working_dir)?;
    Some(updates::Server {
        software: server.software,
        mc_version: server.mc_version?,
    })
}

/// Hours between update checks, and seconds the server must be empty
/// before any idle job starts.
pub fn idle_timing(options: &Options) -> (u64, u64) {
    (
        options.number("updates.every_hours", 1, 720).unwrap_or(3),
        options.number("idle.wait_secs", 15, 86_400).unwrap_or(30),
    )
}

/// Asks whatever the config doesn't settle yet, and saves the replies.
fn ask_idle(config_path: &Path) {
    let options = Options::load(config_path);
    let save = |key: &str, value: String| {
        config_file::set(config_path, key, &value);
    };
    if options.flag("backups.enabled").is_none() {
        println!("Back up the world while no players are online? (y/n)");
        let Some(backups) = ask_yes_no() else {
            return;
        };
        save("backups.enabled", backups.to_string());
        if backups && options.get("backups.every_hours").is_none() {
            println!("At least how many hours between backups? (enter for 6)");
            let Some(hours) = ask_number(6, 1, 720) else {
                return;
            };
            save("backups.every_hours", hours.to_string());
        }
        if backups && options.get("backups.keep").is_none() {
            println!("How many backups should be kept? Each is a full copy. (enter for 5)");
            let Some(keep) = ask_number(5, 1, 100) else {
                return;
            };
            save("backups.keep", keep.to_string());
        }
    }
    if options.flag("updates.enabled").is_none() {
        println!("Update plugins while the server is empty? (y/n)");
        if let Some(updates) = ask_yes_no() {
            save("updates.enabled", updates.to_string());
        }
    }
}

fn has_plugin(plugins: &Path, slug: &str) -> bool {
    fs::read_dir(plugins).ok().into_iter().flatten().flatten().any(|e| {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        // "chunky-" rather than "chunky", so ChunkyBorder doesn't count.
        name.starts_with(&format!("{slug}-")) && name.ends_with(".jar")
    })
}

fn install(plugins: &Path, slug: &str, software: &str, mc_version: &str) -> io::Result<String> {
    // Don't add a second copy next to one that's already there.
    if has_plugin(plugins, slug) {
        return Ok(format!("{slug} is already in plugins/, leaving it."));
    }

    let matching = versions(slug, software, mc_version)?;
    let version = preferred(&matching).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no build for {software} {mc_version} on Modrinth"),
        )
    })?;

    let bytes = modrinth::download_file(&version.file_url)?;
    let name = Path::new(&version.file_name)
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad file name"))?;
    fs::create_dir_all(plugins)?;
    fs::write(plugins.join(name), bytes)?;
    Ok(format!("installed {}", name.to_string_lossy()))
}

/// Builds of `slug` that suit this server, newest first.
pub fn versions(slug: &str, software: &str, mc_version: &str) -> io::Result<Vec<modrinth::VersionInfo>> {
    Ok(suitable(modrinth::get_versions(slug)?, software, mc_version))
}

pub fn suitable(
    versions: Vec<modrinth::VersionInfo>,
    software: &str,
    mc_version: &str,
) -> Vec<modrinth::VersionInfo> {
    let loaders: &[&str] = if software == "folia" {
        &["folia"]
    } else {
        &["paper", "spigot", "bukkit", "purpur"]
    };
    versions
        .into_iter()
        .filter(|v| v.loaders.iter().any(|l| loaders.contains(&l.as_str())))
        .filter(|v| v.game_versions.iter().any(|g| g == mc_version))
        .collect()
}

/// A release over a snapshot when there is one.
pub fn preferred(versions: &[modrinth::VersionInfo]) -> Option<&modrinth::VersionInfo> {
    versions
        .iter()
        .find(|v| !v.version_number.to_ascii_uppercase().contains("SNAPSHOT"))
        .or_else(|| versions.first())
}

/// Works out the software and version from what's inside the jar (so a
/// renamed `server.jar` is fine), then from its file name. None means it
/// doesn't look like it takes Bukkit plugins.
fn detect(jar: &Path, working_dir: &Path) -> Option<Server> {
    let entries = fs::read(jar).map(|b| zip_entry_names(&b)).unwrap_or_default();
    let history = fs::read_to_string(working_dir.join("version_history.json")).ok();
    let history_version = history.as_deref().and_then(|t| {
        let rest = &t[t.find("(MC: ")? + 5..];
        Some(rest[..rest.find(')')?].to_string())
    });

    // Bundled jars (1.18+) hold e.g.
    // META-INF/versions/1.21.4/paper-1.21.4.jar(.patch)
    for entry in &entries {
        let Some(rest) = entry.strip_prefix("META-INF/versions/") else {
            continue;
        };
        let file = rest.rsplit('/').next().unwrap_or(rest);
        let patched = file.ends_with(".jar.patch");
        let Some((software, version)) = parse_name(file.trim_end_matches(".patch")) else {
            continue;
        };
        // Only Paper and its forks ship patches, whatever their name.
        if patched || BUKKIT_FAMILY.contains(&software.as_str()) {
            // Newer patches are all named "server-...", even Folia's.
            let folia = entries.iter().any(|e| e.contains("/folia-api"));
            let software = if folia { "folia".to_string() } else { software };
            return Some(Server { software, mc_version: version });
        }
        return None; // bundled, but e.g. vanilla's server-1.21.4.jar
    }

    // Older jars.
    let file_name = jar.file_name()?.to_string_lossy().to_ascii_lowercase();
    let from_name = parse_name(&file_name).filter(|(s, _)| BUKKIT_FAMILY.contains(&s.as_str()));
    if let Some((software, version)) = from_name {
        return Some(Server { software, mc_version: history_version.or(version) });
    }
    let bukkit_inside = entries.iter().any(|e| {
        e.starts_with("org/bukkit/") || e.contains("/paperclip/")
    });
    bukkit_inside.then(|| Server {
        software: "bukkit".to_string(),
        mc_version: history_version,
    })
}

/// "paper-1.21.4-232.jar" -> ("paper", Some("1.21.4"))
fn parse_name(file: &str) -> Option<(String, Option<String>)> {
    let mut parts = file.strip_suffix(".jar")?.split('-');
    let software = parts.next()?.to_ascii_lowercase();
    let version = parts
        .find(|p| p.contains('.') && p.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .map(String::from);
    Some((software, version))
}

/// Entry names from a zip's central directory. Names are stored
/// uncompressed, so no zip library is needed.
fn zip_entry_names(data: &[u8]) -> Vec<String> {
    let u16_at = |i: usize| data.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
    let u32_at = |i: usize| {
        data.get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let mut names = Vec::new();
    // End-of-central-directory record: last 22 bytes plus any comment.
    let Some(end) = data.windows(4).rposition(|w| w == b"PK\x05\x06") else {
        return names;
    };
    let Some(mut pos) = u32_at(end + 16) else {
        return names;
    };
    while data.get(pos..pos + 4) == Some(&b"PK\x01\x02"[..]) {
        let (Some(name_len), Some(extra), Some(comment)) =
            (u16_at(pos + 28), u16_at(pos + 30), u16_at(pos + 32))
        else {
            break;
        };
        let Some(name) = data.get(pos + 46..pos + 46 + name_len) else {
            break;
        };
        names.push(String::from_utf8_lossy(name).into_owned());
        pos += 46 + name_len + extra + comment;
    }
    names
}