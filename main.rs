mod backup;
mod chunky;
mod config_file;
mod drive;
mod idle;
mod jarsource;
mod mc_proto;
mod modrinth;
mod panel;
mod plugins;
mod schedule;
mod settings;
mod setup;
mod updates;
mod web;
mod webhook;
mod zip;

use panel::PanelConfig;
use schedule::ScheduleConfig;
use web::WebConfig;
use webhook::WebhookConfig;

use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const SENTINEL_NAME: &str = ".restart";
const CONFIG_NAME: &str = "mc-daemon.toml";

/// Minimum size, in bytes, for a `.jar` to be considered "the server jar"
/// during auto-detection. Keeps us from grabbing some small helper/plugin
/// jar that happens to sit in the same folder — real Minecraft server
/// jars (vanilla, Paper, Forge installers' output, etc.) are comfortably
/// above this.
const AUTO_JAR_MIN_BYTES: u64 = 25 * 1024 * 1024;

struct Config {
    /// Working directory the server should run in (where the jar, world,
    /// plugins/ etc all live). Relative paths are resolved against this.
    working_dir: PathBuf,
    /// The full command line, split into program + args, exactly as it
    /// would appear inside the .bat file. e.g.:
    ///   program = "java"
    ///   args    = ["-Xmx4G", "-Xms4G", "-jar", "server.jar", "nogui"]
    program: String,
    args: Vec<String>,
    /// If true, the daemon keeps relaunching after crashes too (exit code
    /// != 0 and no sentinel present), not just after /restart. Off by
    /// default so a genuine crash doesn't loop silently.
    restart_on_crash: bool,
    /// Seconds to wait before relaunching, so you're not slammed into an
    /// instant restart loop if something is actually broken.
    restart_delay_secs: u64,

    /// Sleep-listener / wake-on-join settings. `None` = feature disabled,
    /// daemon behaves exactly as before (exits once the server stops and
    /// there's no restart sentinel).
    sleep: Option<SleepConfig>,

    /// Scheduled daily restart settings. `None` = feature disabled.
    schedule: Option<ScheduleConfig>,

    /// Discord webhook settings. `None` = feature disabled (all
    /// `webhook::notify` calls become silent no-ops).
    webhook: Option<WebhookConfig>,

    /// Web UI ("start button") settings. `None` = feature disabled.
    web: Option<WebConfig>,

    /// Admin panel (console + file editor) settings. `None` = feature
    /// disabled. Separate from `web` above — different port, different
    /// page, no password gate (yet).
    panel: Option<PanelConfig>,

    /// Google Drive backup upload. `None` = feature disabled. Which
    /// account(s), if any, are actually *linked* is tracked separately
    /// by drive.rs's own per-account token files (see
    /// `drive::linked_accounts`), not here — this only carries the
    /// preferences that come from the TOML (whether uploading is on at
    /// all, how many backups to keep per account on Drive, whether to
    /// delete the local copy once every linked account has it). Linking
    /// itself happens at runtime via the console's `/link` command or
    /// the admin panel's Backups tab — never at startup, and never
    /// blocking. The app's own OAuth client ID/secret are hardcoded in
    /// drive.rs, not configured here: they identify the mc-daemon
    /// application to Google, not any particular user's account (see
    /// drive.rs's doc comment on CLIENT_ID/CLIENT_SECRET for why that's
    /// fine for this OAuth client type). `pub(crate)` so
    /// setup::drive_settings can build a drive::Settings from it without
    /// main.rs needing to know anything about the device-code flow
    /// itself.
    drive: Option<DriveConfig>,
}

pub(crate) struct DriveConfig {
    pub(crate) keep: usize,
    pub(crate) delete_local_after_upload: bool,
}

struct SleepConfig {
    /// Port players connect to — same port your real server already binds
    /// (server.properties' server-port, normally 25565). The daemon only
    /// ever holds this port while the server itself is not running.
    port: u16,
    /// MOTD line(s) shown in the multiplayer server list while asleep.
    motd: String,
    /// Message a joining player is kicked with when they trigger a wake-up
    /// (they'll need to manually reconnect once the server's actually up —
    /// there's no way to hold their client open silently through a boot).
    starting_message: String,
}

impl Config {
    fn load(path: &Path) -> io::Result<Config> {
        let text = fs::read_to_string(path)?;

        let mut working_dir: Option<PathBuf> = None;
        let mut command_line: Option<String> = None;
        let mut restart_on_crash = false;
        let mut restart_delay_secs: u64 = 5;

        let mut sleep_enabled = false;
        let mut port: u16 = 25565;
        let mut motd = "Server Offline\\n\u{00A7}eJoin to start it up!".to_string();
        let mut starting_message =
            "Server is starting up, try reconnecting in a few seconds!".to_string();

        let mut schedule_times_raw: Vec<String> = Vec::new();
        let mut schedule_warning_secs: u64 = 60;

        let mut webhook_url: Option<String> = None;
        let mut webhook_username: Option<String> = None;

        let mut web_enabled = false;
        let mut web_port: u16 = 1234;

        let mut panel_enabled = false;
        let mut panel_port: u16 = 8081;
        let mut panel_password: Option<String> = None;

        let mut drive_enabled = false;
        let mut drive_keep: usize = 10;
        let mut drive_delete_local_after_upload = false;

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let value = config_file::unquote(value);

            match key {
                "working_dir" => {
                    // A blank value (`working_dir = ""`) is how someone
                    // leaves this "unset" in the toml — treat it the same
                    // as the key being absent entirely, rather than
                    // turning it into an empty PathBuf. `current_dir("")`
                    // is rejected by Windows (os error 123) and does
                    // nothing useful on other platforms either, so this
                    // falls through to the "." default below instead.
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        working_dir = Some(PathBuf::from(trimmed));
                    }
                }
                "command" => command_line = Some(value.to_string()),
                "restart_on_crash" => restart_on_crash = value.eq_ignore_ascii_case("true"),
                "restart_delay_secs" => {
                    restart_delay_secs = value.parse().unwrap_or(5);
                }
                "sleep.enabled" => sleep_enabled = value.eq_ignore_ascii_case("true"),
                "sleep.port" => port = value.parse().unwrap_or(25565),
                "sleep.motd" => motd = unescape(value),
                "sleep.starting_message" => starting_message = unescape(value),
                // Comma-separated list of "HH:MM" times, e.g.
                // "04:00, 16:00". Empty/absent = scheduled restarts off.
                "schedule.restart_times" => {
                    schedule_times_raw = value
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                "schedule.warning_secs" => {
                    schedule_warning_secs = value.parse().unwrap_or(60);
                }
                "webhook.url" => {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with("http") {
                        eprintln!("[mc-daemon] ignoring webhook.url: it should start with http.");
                    } else if !trimmed.is_empty() {
                        webhook_url = Some(trimmed.to_string());
                    }
                }
                "webhook.username" => {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        webhook_username = Some(trimmed.to_string());
                    }
                }
                "web.enabled" => web_enabled = value.eq_ignore_ascii_case("true"),
                "web.port" => web_port = value.parse().unwrap_or(1234),
                // Separate admin panel: console + file editor. Its own
                // port, deliberately NOT gated behind web.password — see
                // panel.rs module docs for the "no auth yet" warning.
                "panel.enabled" => panel_enabled = value.eq_ignore_ascii_case("true"),
                "panel.port" => panel_port = value.parse().unwrap_or(8081),
                "panel.password" => {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        panel_password = Some(trimmed.to_string());
                    }
                }
                "drive.enabled" => drive_enabled = value.eq_ignore_ascii_case("true"),
                // How many backups to keep *on Drive*. Independent of
                // backups.keep (the local count) — someone may well want
                // fewer local copies than remote ones, or vice versa.
                "drive.keep" => {
                    drive_keep = value.parse().unwrap_or(10).max(1);
                }
                "drive.delete_local_after_upload" => {
                    drive_delete_local_after_upload = value.eq_ignore_ascii_case("true");
                }
                _ => { /* ignore unknown keys */ }
            }
        }

        let working_dir = working_dir.unwrap_or_else(|| PathBuf::from("."));
        // Blank or missing: find the jar automatically. Memory and JVM
        // flags are asked for on first launch.
        let command_line = command_line
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| "java -jar auto nogui".to_string());

        let parts = split_command_line(&command_line);
        let mut iter = parts.into_iter();
        let program = iter
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "`command` is empty"))?;
        let mut args: Vec<String> = iter.collect();

        // Locate the jar if `command` leaves it out or names one that
        // isn't in working_dir.
        resolve_jar(&mut args, &working_dir, path);

        let sleep = if sleep_enabled {
            Some(SleepConfig {
                port,
                motd,
                starting_message,
            })
        } else {
            None
        };

        let mut parsed_times = Vec::new();
        for raw in &schedule_times_raw {
            match schedule::parse_time(raw) {
                Some(t) => parsed_times.push(t),
                None => eprintln!(
                    "[mc-daemon] ignoring invalid schedule.restart_times entry: \"{raw}\" (expected HH:MM)"
                ),
            }
        }
        let schedule = if parsed_times.is_empty() {
            None
        } else {
            Some(ScheduleConfig {
                times: parsed_times,
                warning_secs: schedule_warning_secs,
            })
        };

        let webhook = webhook_url.map(|url| WebhookConfig {
            url,
            username: webhook_username,
        });

        // The start button has no password, by choice.
        let web = web_enabled.then(|| WebConfig { port: web_port });

        // Admin panel requires a password to actually turn on, same
        // reason: this is dangerous
        // unauthenticated since it can read/write arbitrary files under
        // working_dir and run arbitrary console commands. Warn and
        // disable rather than run it open.
        let panel = if panel_enabled {
            match panel_password {
                Some(password) => {
                    println!(
                        "[mc-daemon] admin panel will require a password on port {panel_port} — \
                         still recommend LAN/VPN/tunnel rather than exposing it publicly."
                    );
                    Some(PanelConfig {
                        port: panel_port,
                        working_dir: working_dir.clone(),
                        password,
                        config_path: path.to_path_buf(),
                    })
                }
                None => {
                    eprintln!(
                        "[mc-daemon] panel.enabled=true but panel.password is missing/empty — admin panel disabled."
                    );
                    None
                }
            }
        } else {
            None
        };

        // No credential validation needed here — the OAuth client
        // ID/secret are hardcoded in drive.rs (they identify the app,
        // not the user), so drive.enabled=true is all it takes.
        let drive = drive_enabled.then(|| DriveConfig {
            keep: drive_keep,
            delete_local_after_upload: drive_delete_local_after_upload,
        });

        Ok(Config {
            working_dir,
            program,
            args,
            restart_on_crash,
            restart_delay_secs,
            sleep,
            schedule,
            webhook,
            web,
            panel,
            drive,
        })
    }
}

/// Turns the literal two-character sequence `\n` typed in the toml value
/// into an actual newline, since our parser doesn't do real escaping.
fn unescape(s: &str) -> String {
    s.replace("\\n", "\n")
}

/// Splits a command line the same way a shell/.bat would: whitespace
/// separated, respecting "double quoted" chunks so paths with spaces
/// (very common on Windows: `Program Files`) survive intact.
fn split_command_line(line: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Every folder to search for a jar: `working_dir` and its immediate
/// parent, then the same for the folder holding the daemon binary (often
/// the same folder as `working_dir`, hence the dedup). Used to be every
/// ancestor up to the filesystem root; narrowed to just one folder up so
/// auto-detection can't wander into unrelated directories. Paths are made
/// absolute first, because a relative one like "." has no real parent to
/// walk. Deliberately not `fs::canonicalize`d: on Windows that yields a
/// `\\?\` path, which `java` can't parse.
fn jar_search_dirs(working_dir: &Path) -> Vec<PathBuf> {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut starts = vec![cwd.join(working_dir)];
    if let Some(exe_dir) = env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        starts.push(exe_dir);
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    for start in &starts {
        for dir in start.ancestors().take(2) {
            if !dirs.iter().any(|d| d == dir) {
                dirs.push(dir.to_path_buf());
            }
        }
    }
    dirs
}

/// The largest `.jar` of at least `AUTO_JAR_MIN_BYTES` directly inside
/// `dir` (no recursion into subfolders).
fn largest_jar_in(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let is_jar = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("jar"))
                .unwrap_or(false);
            let metadata = entry.metadata().ok()?;
            (is_jar && metadata.is_file() && metadata.len() >= AUTO_JAR_MIN_BYTES)
                .then(|| (path, metadata.len()))
        })
        .max_by_key(|(_, size)| *size)
        .map(|(path, _)| path)
}

/// Fills in or corrects the `-jar` value in `args`. A jar that exists
/// where `command` says it is stays untouched. A named jar that doesn't
/// (e.g. `server.jar`) is looked for by name in `jar_search_dirs`. A
/// missing value or `auto` picks the first folder with a large jar, then
/// asks for a quick y/n confirmation on it since this is just a guess,
/// saving the answer as `jar` so it is only asked once —
/// answering "n" lets you paste the exact path instead. With no `-jar`
/// flag at all (e.g. Forge run scripts) nothing happens.
fn resolve_jar(args: &mut Vec<String>, working_dir: &Path, config_path: &Path) {
    let Some(pos) = args.iter().position(|a| a == "-jar") else {
        return;
    };
    let wanted = args.get(pos + 1).cloned().unwrap_or_default();
    let auto = wanted.is_empty() || wanted.eq_ignore_ascii_case("auto");
    if !auto && working_dir.join(&wanted).is_file() {
        return;
    }
    // Confirmed on an earlier launch.
    if let Some(saved) = auto.then(|| config_file::get(config_path, "jar")).flatten() {
        if working_dir.join(&saved).is_file() {
            match args.get_mut(pos + 1) {
                Some(slot) => *slot = saved,
                None => args.push(saved),
            }
            return;
        }
        println!("[mc-daemon] the saved jar {saved} is gone, looking again.");
    }

    let dirs = jar_search_dirs(working_dir);
    let found = if auto {
        dirs.iter().find_map(|dir| largest_jar_in(dir))
    } else {
        Path::new(&wanted).file_name().and_then(|name| {
            dirs.iter().map(|dir| dir.join(name)).find(|p| p.is_file())
        })
    };

    let found = match found {
        Some(found) => {
            if auto {
                match confirm_jar(&found) {
                    Some(confirmed) => confirmed,
                    None => return, // no console to answer from; leave args as-is
                }
            } else {
                found
            }
        }
        None => {
            let what = if auto { "a large .jar" } else { wanted.as_str() };
            eprintln!("[mc-daemon] couldn't find {what}. Folders checked:");
            for dir in &dirs {
                eprintln!("[mc-daemon]   {}", dir.display());
            }
            match ask_jar_path() {
                Some(path) => path,
                None => return,
            }
        }
    };

    println!("[mc-daemon] using jar {}", found.display());
    let value = strip_verbatim_prefix(&found).to_string_lossy().into_owned();
    if auto {
        // Single quotes keep Windows backslashes literal.
        config_file::set(config_path, "jar", &format!("'{value}'"));
    }
    match args.get_mut(pos + 1) {
        Some(slot) => *slot = value,
        None => args.push(value),
    }
}

/// Asks "is this the right jar?" for an auto-detected guess. "y" keeps
/// it; "n" asks for the real path instead. `None` means there's no
/// console to answer from (same convention as `setup::read_line`), in
/// which case the caller should just fall back to not touching `args`.
fn confirm_jar(found: &Path) -> Option<PathBuf> {
    println!("[mc-daemon] found what looks like the server jar:");
    println!("[mc-daemon]   {}", found.display());
    print!("[mc-daemon] is that the right one? (y/n) ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    loop {
        line.clear();
        match io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" | "" => return Some(found.to_path_buf()),
            "n" | "no" => return ask_jar_path(),
            _ => {
                print!("[mc-daemon] please answer y or n: ");
                let _ = io::stdout().flush();
            }
        }
    }
}

/// Asks for a literal path to the jar, e.g.
/// "C:\Users\jorda\Downloads\mcda\purpur-26.3-2662.jar". Keeps asking
/// until given a path that exists and is a file, or the console goes
/// away (`None`).
fn ask_jar_path() -> Option<PathBuf> {
    loop {
        print!(
            "[mc-daemon] paste the path to the jar: "
        );
        let _ = io::stdout().flush();
        let mut line = String::new();
        match io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let typed = line.trim().trim_matches('"');
        if typed.is_empty() {
            return None;
        }
        let path = PathBuf::from(typed);
        if path.is_file() {
            return Some(path);
        }
        println!("[mc-daemon] that doesn't look like a file: {}", path.display());
    }
}

/// Strips a Windows verbatim-path prefix (`\\?\` or `\\?\UNC\`) if present,
/// returning the path unchanged on other platforms or if there's no such
/// prefix. These prefixes are produced by `std::fs::canonicalize` on
/// Windows but aren't understood by ordinary command-line tools like
/// `java` when passed as an argument — only by Windows API calls that
/// accept them explicitly. Defensive belt-and-suspenders: nothing in this
/// file should currently hand a canonicalized path to `strip_verbatim_prefix`'s
/// callers, but path-handling bugs here are exactly the kind that are
/// cheap to guard against and annoying to debug from a user's crash log.
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn sentinel_path(working_dir: &Path) -> PathBuf {
    working_dir.join(SENTINEL_NAME)
}

fn take_and_clear_sentinel(working_dir: &Path) -> bool {
    let path = sentinel_path(working_dir);
    if path.exists() {
        let _ = fs::remove_file(&path);
        true
    } else {
        false
    }
}

/// Spawns a thread that reads lines from this daemon's own stdin (i.e.
/// whatever you type into this console window) and forwards each line into
/// `tx`. Spawned exactly ONCE for the whole daemon lifetime (see `main`),
/// unlike the per-server-run channel used before scheduled restarts
/// existed — the scheduler thread needs a stable, long-lived `Sender` it
/// can hold onto across sleep/wake cycles, so the console-forwarding and
/// scheduler-command paths now share a single channel for the daemon's
/// entire life instead of each server run getting its own.
fn spawn_stdin_forwarder(tx: Sender<String>) {
    thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break; // receiver gone — daemon shutting down
                    }
                }
                Err(_) => break,
            }
        }
    });
}

/// Intercepts "/link", "/unlink <email>" and "/accounts" typed into the
/// console, runs them against drive.rs's non-blocking device-code API,
/// and prints the results — all without blocking the console thread or
/// anything downstream of it (same reasoning as `handle_sleeping_connection`'s
/// non-blocking accept loop: the whole point of drive.rs's `start_link`/
/// `poll_link` split is that nothing here has to sit in a loop waiting
/// on Google or on the user finishing the browser flow).
///
/// Returns a new (sender, receiver) pair: send into the returned sender
/// exactly as you would have into `tx` before, and read from the
/// returned receiver exactly as you would have from `rx` — every other
/// line is passed through unchanged. Takes (and consumes) the daemon's
/// existing `tx`/`rx` pair purely so a single background thread can hold
/// the one "link attempt in progress, if any" slot.
fn spawn_drive_console_commands(
    working_dir: PathBuf,
    tx: Sender<String>,
    rx: Receiver<String>,
) -> (Sender<String>, Receiver<String>) {
    let (filtered_tx, filtered_rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        // At most one link attempt in flight at a time — starting a new
        // one (by typing /link again) simply replaces whatever attempt
        // was pending, same as re-clicking "link a new account" in the
        // panel would (see panel.rs's own poller, which shares this same
        // one-attempt-at-a-time model via its own handle).
        let mut pending: Option<drive::LinkHandle> = None;

        loop {
            // Poll any in-progress link attempt on its own schedule
            // whenever the console has been quiet for a moment, so
            // approving it in the browser is noticed promptly even if
            // nobody types anything else.
            let line = match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(l) => Some(l),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };

            if let Some(line) = line {
                let trimmed = line.trim();
                let lower = trimmed.to_ascii_lowercase();
                if lower == "/link" || lower == "link" {
                    match drive::start_link() {
                        Ok(handle) => {
                            println!("[mc-daemon] To link a Google Drive account for backups:");
                            println!("[mc-daemon]   1. On any device, go to: {}", handle.verification_url);
                            println!("[mc-daemon]   2. Enter this code: {}", handle.user_code);
                            println!("[mc-daemon] Waiting for you to finish — type /accounts to check progress.");
                            pending = Some(handle);
                        }
                        Err(e) => eprintln!("[mc-daemon] couldn't start linking Google Drive: {e}"),
                    }
                } else if let Some(email) = lower.strip_prefix("/unlink ").or_else(|| lower.strip_prefix("unlink ")) {
                    let email = email.trim();
                    if email.is_empty() {
                        eprintln!("[mc-daemon] usage: /unlink <email>");
                    } else if !drive::is_linked(&working_dir, email) {
                        eprintln!("[mc-daemon] {email} isn't linked.");
                    } else {
                        match drive::unlink(&working_dir, email) {
                            Ok(()) => println!("[mc-daemon] unlinked {email}."),
                            Err(e) => eprintln!("[mc-daemon] couldn't unlink {email}: {e}"),
                        }
                    }
                } else if lower == "/accounts" || lower == "accounts" {
                    let accounts = drive::linked_accounts(&working_dir);
                    if accounts.is_empty() {
                        println!("[mc-daemon] no Google Drive accounts linked. Type /link to add one.");
                    } else {
                        println!("[mc-daemon] linked Google Drive accounts:");
                        for email in &accounts {
                            println!("[mc-daemon]   {email}");
                        }
                    }
                    if pending.is_some() {
                        println!("[mc-daemon] a link attempt is in progress — finish it in your browser.");
                    }
                } else if filtered_tx.send(line).is_err() {
                    break;
                }
            }

            if let Some(handle) = pending.as_mut() {
                match drive::poll_link(&working_dir, handle) {
                    drive::LinkPoll::Pending => {}
                    drive::LinkPoll::Linked { email } => {
                        println!("[mc-daemon] linked Google Drive account: {email}");
                        pending = None;
                    }
                    drive::LinkPoll::Denied => {
                        eprintln!("[mc-daemon] Google Drive link was denied.");
                        pending = None;
                    }
                    drive::LinkPoll::Expired => {
                        eprintln!("[mc-daemon] Google Drive link code expired — type /link to try again.");
                        pending = None;
                    }
                    drive::LinkPoll::Error(e) => {
                        eprintln!("[mc-daemon] couldn't link Google Drive: {e}");
                        pending = None;
                    }
                }
            }
        }
    });
    (tx, filtered_rx)
}

/// Writes `eula=true` to eula.txt in `working_dir`, so the server doesn't
/// quit on first run asking for it. Note that this accepts the Minecraft
/// EULA (https://aka.ms/MinecraftEULA) on the operator's behalf. A file
/// that already says `eula=true` is left alone. A failed write is only a
/// warning: the launch still goes ahead.
fn ensure_eula(working_dir: &Path) {
    let path = working_dir.join("eula.txt");
    let accepted = fs::read_to_string(&path)
        .map(|text| text.lines().any(|l| l.trim().eq_ignore_ascii_case("eula=true")))
        .unwrap_or(false);
    if accepted {
        return;
    }
    match fs::write(&path, "eula=true\n") {
        Ok(()) => println!("[mc-daemon] wrote eula=true to {}", path.display()),
        Err(e) => eprintln!("[mc-daemon] couldn't write {}: {e}", path.display()),
    }
}

fn launch_once(config: &Config) -> io::Result<Child> {
    println!(
        "[mc-daemon] launching: {} {}",
        config.program,
        config.args.join(" ")
    );
    println!("[mc-daemon] working dir: {}", config.working_dir.display());

    ensure_eula(&config.working_dir);
    updates::apply(&config.working_dir);
    updates::ensure_helper(
        &config.working_dir,
        setup::server_info(&config.working_dir, &config.args).as_ref(),
    );

    Command::new(&config.program)
        .args(&config.args)
        .current_dir(&config.working_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
}

/// Runs the real server to completion — launches it, forwards whatever
/// arrives on `rx` into its stdin (this now includes BOTH lines you type
/// into the daemon's console AND synthetic commands from the scheduler,
/// e.g. `say ...` warnings and `stop`), and rides out as many
/// /restart cycles as the sentinel file triggers — then returns once the
/// server has genuinely stopped (no restart requested).
///
/// `server_running` is flipped true right before each launch and false
/// once the server has fully stopped (no more restarts pending), so the
/// scheduler thread can check "is there actually a server to restart
/// right now" without needing to know anything about child processes.
fn run_server_until_stopped(
    config: &Config,
    rx: &Receiver<String>,
    server_running: &Arc<AtomicBool>,
) {
    loop {
        let mut child = match launch_once(config) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[mc-daemon] failed to launch '{}': {e}", config.program);
                std::process::exit(1);
            }
        };
        server_running.store(true, Ordering::SeqCst);

        let child_stdin = child.stdin.take().expect("piped stdin");

        let exit_status;
        {
            let mut writer = child_stdin;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        exit_status = status;
                        break;
                    }
                    Ok(None) => { /* still running */ }
                    Err(e) => {
                        eprintln!("[mc-daemon] error polling child: {e}");
                    }
                }

                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(line) => {
                        if writeln!(writer, "{line}").is_err() {
                            // stdin pipe broke - process is likely gone;
                            // fall through to try_wait to confirm/collect it.
                        }
                        let _ = writer.flush();
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => match child.wait() {
                        Ok(status) => {
                            exit_status = status;
                            break;
                        }
                        Err(e) => {
                            eprintln!("[mc-daemon] error waiting on child: {e}");
                            std::process::exit(1);
                        }
                    },
                }
            }
        }

        server_running.store(false, Ordering::SeqCst);
        println!("[mc-daemon] server process exited: {exit_status}");

        let wants_restart = take_and_clear_sentinel(&config.working_dir);

        if wants_restart {
            println!(
                "[mc-daemon] restart sentinel found — relaunching in {}s...",
                config.restart_delay_secs
            );
            webhook::notify(&config.webhook, webhook::Event::RestartCommandSeen);
            thread::sleep(Duration::from_secs(config.restart_delay_secs));
            continue;
        }

        if !exit_status.success() && config.restart_on_crash {
            println!(
                "[mc-daemon] process exited with error and restart_on_crash=true — relaunching in {}s...",
                config.restart_delay_secs
            );
            webhook::notify(
                &config.webhook,
                webhook::Event::Crashed {
                    exit_code: exit_status.code(),
                },
            );
            thread::sleep(Duration::from_secs(config.restart_delay_secs));
            continue;
        }

        if !exit_status.success() {
            webhook::notify(
                &config.webhook,
                webhook::Event::Crashed {
                    exit_code: exit_status.code(),
                },
            );
        } else {
            webhook::notify(&config.webhook, webhook::Event::ServerStopped);
        }

        println!("[mc-daemon] server stopped normally, no restart requested.");
        break;
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

/// Handles one incoming connection while the daemon is in sleep mode:
/// reads the handshake, then either answers Status (fake MOTD) or Login
/// (kick + wake). Returns true if this connection was a real join
/// attempt (meaning: go wake the server up).
fn handle_sleeping_connection(
    mut stream: std::net::TcpStream,
    motd: &str,
    starting_message: &str,
) -> bool {
    let handshake = {
        let (id, body) = match mc_proto::read_packet(&mut stream) {
            Ok(v) => v,
            Err(_) => return false,
        };
        if id != 0x00 {
            return false;
        }
        match mc_proto::parse_handshake(&body) {
            Ok(h) => h,
            Err(_) => return false,
        }
    };

    match handshake.next_state {
        1 => {
            // Status: server list ping. Build a minimal valid status JSON.
            // Kept intentionally simple (no favicon) — hand-rolled so we
            // don't need a JSON dependency for one small object.
            let motd_escaped = json_escape(motd);
            let status_json = format!(
                r#"{{"version":{{"name":"Offline","protocol":{protocol}}},"players":{{"max":0,"online":0}},"description":{{"text":"{motd}"}}}}"#,
                protocol = handshake.protocol_version,
                motd = motd_escaped,
            );
            let _ = mc_proto::serve_status(&mut stream, &status_json);
            false
        }
        2 | 3 => {
            // Login (or modern Transfer intent): someone's actually trying
            // to join. Consume their Login Start packet (ignore contents —
            // we don't need the username), kick with the "starting up"
            // message, and report back that we should wake the server.
            let _ = mc_proto::read_packet(&mut stream); // Login Start, discarded
            let reason_json = format!(r#"{{"text":"{}"}}"#, json_escape(starting_message));
            let _ = mc_proto::kick_during_login(&mut stream, &reason_json);
            true
        }
        _ => false,
    }
}

/// Console commands typed while asleep that manually trigger a wake-up,
/// same as a real join attempt would. Matched case-insensitively.
const MANUAL_WAKE_COMMANDS: &[&str] = &["start", "wake", "wakeup", "wake up"];

/// Runs the sleep listener on the Minecraft port until either a real join
/// attempt or a manual `start` typed into the console wakes it up, then
/// returns (having already dropped the listener, so the caller is free to
/// launch the real server and let it bind the same port fresh). While
/// asleep this is the ONLY thing bound to the port.
///
/// The listener is non-blocking so this loop can also poll `rx` (the same
/// stdin-forwarding channel used everywhere else) on the same cadence —
/// that's what lets typing `start` wake the server without a real player
/// connecting. Connections are still handled one at a time (not farmed
/// out to worker threads) since sleep-mode traffic is just the occasional
/// server-list ping or join attempt — no need for concurrency, and it
/// keeps "did someone just try to join, or did the console ask us to
/// start" trivial to detect: as soon as either happens, we stop and
/// return.
fn run_sleep_listener(sleep: &SleepConfig, webhook: &Option<WebhookConfig>, rx: &Receiver<String>) {
    let listener = match TcpListener::bind(("0.0.0.0", sleep.port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "[mc-daemon] failed to bind sleep listener on port {}: {e}",
                sleep.port
            );
            eprintln!("[mc-daemon] is something else already using that port?");
            std::process::exit(1);
        }
    };
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("[mc-daemon] failed to set sleep listener non-blocking: {e}");
        std::process::exit(1);
    }
    println!(
        "[mc-daemon] sleeping — listening on :{} with MOTD \"{}\"",
        sleep.port,
        sleep.motd.replace('\n', " / ")
    );
    println!("[mc-daemon] type \"start\" and press enter to wake the server manually.");
    webhook::notify(
        webhook,
        webhook::Event::Sleeping {
            motd: Box::leak(sleep.motd.clone().into_boxed_str()),
        },
    );

    let manual_wake = 'outer: loop {
        // Drain every console line available right now. A manual wake
        // command wins immediately; anything else typed while asleep
        // (there's no server yet to send it to) is discarded rather than
        // queued, so it doesn't get unexpectedly replayed into the
        // server's stdin once it launches.
        loop {
            match rx.try_recv() {
                Ok(line) => {
                    if MANUAL_WAKE_COMMANDS.contains(&line.trim().to_ascii_lowercase().as_str()) {
                        break 'outer true;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }

        match listener.accept() {
            Ok((stream, _addr)) => {
                // accept() came off a non-blocking listener, but the
                // connection itself should behave normally (blocking
                // reads/writes) for the handshake exchange below.
                if let Err(e) = stream.set_nonblocking(false) {
                    eprintln!("[mc-daemon] failed to set connection blocking: {e}");
                    continue;
                }
                let woke = handle_sleeping_connection(stream, &sleep.motd, &sleep.starting_message);
                if woke {
                    break 'outer false;
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(200));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(200));
            }
        }
    };

    // Drop (and therefore fully close/unbind) the listener before
    // returning, so the caller can launch the real server and let it bind
    // this exact port itself without any conflict. There's a small window
    // between this drop and the real server's own bind call where nothing
    // is listening — a join attempt in that window just fails to connect
    // rather than getting the "starting up" kick message. Accepted
    // trade-off in exchange for not running a proxy in front of live
    // gameplay traffic.
    drop(listener);
    if manual_wake {
        println!("[mc-daemon] \"start\" received on console — releasing port and starting server...");
    } else {
        println!("[mc-daemon] join attempt received — releasing port and waking server...");
    }
    webhook::notify(webhook, webhook::Event::Waking);
}

fn main() {
    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let config_path = exe_dir.join(CONFIG_NAME);

    if !config_path.is_file() {
        match fs::write(&config_path, config_file::TEMPLATE) {
            Ok(()) => {
                println!("[mc-daemon] no {CONFIG_NAME} found here — created one with default settings:");
                println!("[mc-daemon]   {}", config_path.display());
                println!(
                    "[mc-daemon] starting up with defaults now — edit that file and restart whenever you want to change something."
                );
            }
            Err(e) => {
                eprintln!(
                    "[mc-daemon] no {CONFIG_NAME} found, and couldn't create one at {}: {e}",
                    config_path.display()
                );
                eprintln!("[mc-daemon] continuing with built-in defaults for this run.");
            }
        }
    }

    if let Err(e) = config_file::upgrade(&config_path) {
        eprintln!("[mc-daemon] couldn't tidy up {CONFIG_NAME}: {e}");
    }
    let working_dir = config_file::get(&config_path, "working_dir").unwrap_or_else(|| ".".to_string());
    config_file::import_state_files(&config_path, Path::new(&working_dir));

    // Checked before any questions are answered.
    let first_setup = config_file::get(&config_path, "sleep.enabled").is_none()
        || config_file::get(&config_path, "web.enabled").is_none();

    setup::restarts(&config_path);
    setup::all_options(&config_path);

    let mut config = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[mc-daemon] failed to load {}: {e}", config_path.display());
            eprintln!("[mc-daemon] see mc-daemon.example.toml for the expected format.");
            std::process::exit(1);
        }
    };

    // First-run questions. Must come before the stdin forwarder below,
    // which would otherwise swallow the answers.
    let options = setup::Options::load(&config_path);
    setup::first_run(&config_path, &config.working_dir, &config.args, &options);
    setup::jvm_flags(&config_path, &config.working_dir, &config.program, &mut config.args, &options);
    let chunky_radius = setup::chunky(&config_path, &config.working_dir, &config.args, &options);
    setup::tweaks(&config_path, &config.working_dir, &options);
    let (mut backups, update_server) = setup::idle(&config_path, &config.working_dir, &config.args);
    config.drive = setup::google_drive(&config_path, &config.working_dir, backups.is_some());
    if first_setup {
        setup::toml_note(&config_path);
    }
    // Reloaded so it includes the answers just given.
    let (update_hours, wait_secs) = setup::idle_timing(&setup::Options::load(&config_path));

    // Google Drive, when configured (drive.enabled=true), just needs its
    // preferences (keep/delete_local_after_upload) carried into the
    // backup settings — nothing here waits for an account to be linked.
    // Linking (and unlinking, and seeing what's linked) happens later,
    // at any time, through the console's `/link`/`/unlink`/`/accounts`
    // commands (see `handle_drive_console_command` and the link-polling
    // thread spawned below) or the admin panel's Backups tab. With zero
    // accounts linked, `drive::upload_all` simply has nothing to upload
    // to yet (see its doc comment) — the daemon still starts normally.
    //
    // Only set at all when local backups (`backups.enabled`) are also
    // on: Drive upload is a step inside backup::run(), so with local
    // backups off there's nothing that would ever call it.
    if let (Some(backup_settings), Some(drive_config)) = (backups.as_mut(), config.drive.as_ref()) {
        backup_settings.drive = Some(setup::drive_settings(drive_config));
    }

    // Single stdin-forwarding channel for the ENTIRE daemon lifetime.
    // Carries both lines you type into this console and synthetic
    // commands from the scheduler thread (say/stop), regardless of
    // how many sleep/wake/restart cycles happen — this is what lets the
    // scheduler hold a stable Sender across all of them.
    let (tx, rx) = mpsc::channel::<String>();
    spawn_stdin_forwarder(tx.clone());

    let server_running = Arc::new(AtomicBool::new(false));

    // "/backup" (or the bare "backup" alias) is pulled out of the
    // console stream here, at the very earliest point after the raw
    // stdin forwarder — before updates::intercept, and so before any
    // line could reach the actual Minecraft process — so it can never
    // leak through as a literal (and meaningless) server command. Only
    // wired up when backups are actually configured; otherwise
    // idle::spawn gets no receiver and these fall through to
    // updates::intercept like any other line (which, same as any
    // command the server doesn't recognize, is the server's problem,
    // not this daemon's).
    const MANUAL_BACKUP_COMMANDS: &[&str] = &["/backup", "backup"];
    let (manual_backup, rx) = if backups.is_some() {
        let (backup_tx, backup_rx) = mpsc::channel::<()>();
        let (filtered_tx, filtered_rx) = mpsc::channel::<String>();
        thread::spawn(move || {
            for line in rx {
                if MANUAL_BACKUP_COMMANDS.contains(&line.trim().to_ascii_lowercase().as_str()) {
                    let _ = backup_tx.send(());
                } else if filtered_tx.send(line).is_err() {
                    break;
                }
            }
        });
        (Some(backup_rx), filtered_rx)
    } else {
        (None, rx)
    };

    // "/link", "/unlink <email>" and "/accounts" are pulled out of the
    // console stream the same way "/backup" is above: before anything
    // else can see the line, so a typo'd or in-progress link attempt
    // never leaks through to the Minecraft process. Unlike "/backup"
    // these aren't gated on any config flag — linking an account is how
    // Drive gets configured in the first place, so the commands always
    // work (drive::upload_all simply has nothing to do yet if
    // drive.enabled is false or no backups are configured).
    let (tx, rx) = spawn_drive_console_commands(config.working_dir.clone(), tx, rx);

    // Daemon commands are picked out before lines reach the server.
    let (server_tx, server_rx) = mpsc::channel::<String>();
    updates::intercept(
        config.working_dir.clone(),
        setup::server_info(&config.working_dir, &config.args),
        rx,
        server_tx,
        tx.clone(),
        server_running.clone(),
    );
    let rx = server_rx;

    idle::spawn(
        config.working_dir.clone(),
        idle::Jobs {
            chunky_radius,
            backups,
            updates: update_server,
            update_hours,
            wait_secs,
            manual_backup,
        },
        tx.clone(),
        server_running.clone(),
    );

    if let Some(schedule) = config.schedule.as_ref() {
        // ScheduleConfig doesn't implement Clone (times: Vec + u64 both
        // could, but we construct a fresh owned copy explicitly here
        // rather than deriving Clone on a config type only ever meant to
        // be built once, to keep the struct's purpose obvious).
        let owned_schedule = ScheduleConfig {
            times: schedule.times.clone(),
            warning_secs: schedule.warning_secs,
        };
        schedule::spawn(
            owned_schedule,
            config.working_dir.clone(),
            tx.clone(),
            server_running.clone(),
            config.webhook.clone(),
        );
        println!(
            "[mc-daemon] scheduled restarts enabled: {} time(s) configured",
            schedule.times.len()
        );
    }

    if let Some(web) = config.web.as_ref() {
        // Same reasoning as ScheduleConfig above: build a fresh owned
        // copy rather than deriving Clone on a config meant to be built
        // once. Runs for the daemon's whole lifetime, independent of
        // sleep/wake cycles, so the page is reachable whether the server
        // is asleep or already running.
        let owned_web = WebConfig {
            port: web.port,
        };
        web::spawn(owned_web, tx.clone(), server_running.clone());
    }

    if let Some(panel) = config.panel.as_ref() {
        // Same "runs for the daemon's whole lifetime, independent of
        // sleep/wake" reasoning as the web UI above.
        let owned_panel = PanelConfig {
            port: panel.port,
            working_dir: panel.working_dir.clone(),
            password: panel.password.clone(),
            config_path: panel.config_path.clone(),
        };
        panel::spawn(owned_panel, tx.clone(), server_running.clone());
    }

    let Some(sleep) = &config.sleep else {
        // Sleep mode off: behave exactly like the original daemon. Launch
        // once, ride out restarts, exit when the server truly stops.
        run_server_until_stopped(&config, &rx, &server_running);
        return;
    };

    // Main sleep/wake loop: idle listener (blocks until someone tries to
    // join) -> run the real server until it stops -> back to idle
    // listener, forever.
    loop {
        run_sleep_listener(sleep, &config.webhook, &rx);
        run_server_until_stopped(&config, &rx, &server_running);
        println!("[mc-daemon] server stopped — returning to sleep.");
    }
}