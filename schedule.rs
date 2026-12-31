use crate::webhook::{self, WebhookConfig};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct ScheduleConfig {
    /// Times of day, as "HH:MM" (24-hour, local time), to trigger a
    /// restart. e.g. ["04:00", "16:00"] for twice a day.
    pub times: Vec<(u32, u32)>,
    /// Seconds of in-game warning before the restart actually happens.
    /// A `say` broadcast fires at this mark, then again at a few
    /// shorter intervals as it counts down (see WARNING_MARKS).
    pub warning_secs: u64,
}

/// Countdown marks (seconds-remaining) at which an additional warning is
/// broadcast, on top of the initial one at `warning_secs`. Only marks
/// smaller than `warning_secs` are actually used for a given config.
const WARNING_MARKS: &[u64] = &[30, 10, 5, 3, 2, 1];

/// Parses a "HH:MM" string into (hour, minute). Returns None on anything
/// malformed rather than panicking — a bad schedule entry should be
/// logged and skipped, not take the whole daemon down.
pub fn parse_time(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some((h, m))
}

/// Seconds since midnight, local time, for the current moment.
/// Hand-rolled (no `chrono`) using the same std-only philosophy as the
/// rest of this project: derive local time from the system's UTC offset
/// via `time` crate's absence — instead we shell out to nothing and just
/// use `SystemTime` + a fixed approach: read the OS-reported local
/// offset once via `std::process` is overkill, so instead we rely on
/// `time::OffsetDateTime`... which we don't have either. Simplest
/// std-only route: format via `chrono`-free manual UTC calculation is
/// wrong for non-UTC servers, so instead we ask the OS for local time
/// through `std::time` is impossible without a crate.
///
/// Practical resolution: Windows/most consumer setups run the game
/// server in the machine's local timezone and that's what "04:00" means
/// to a person configuring this. Rather than pull in a timezone crate,
/// we read local time via `std::process::Command` calling into the OS's
/// own date command, which already knows the local offset correctly
/// (handles DST automatically, no hand-rolled offset math to get wrong).
fn local_hour_minute_now() -> Option<(u32, u32)> {
    #[cfg(windows)]
    {
        // "HH:mm" in 24-hour form, locale-invariant.
        let output = std::process::Command::new("cmd")
            .args(["/C", "echo %time%"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        let trimmed = text.trim();
        // %time% typically looks like "14:32:07.55" — just need H:M.
        let mut parts = trimmed.splitn(3, ':');
        let h: u32 = parts.next()?.trim().parse().ok()?;
        let m: u32 = parts.next()?.trim().parse().ok()?;
        Some((h, m))
    }
    #[cfg(not(windows))]
    {
        let output = std::process::Command::new("date")
            .arg("+%H:%M")
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        let (h, m) = text.trim().split_once(':')?;
        Some((h.parse().ok()?, m.parse().ok()?))
    }
}

/// Spawns the scheduler thread. `stdin_tx` is the SAME channel the daemon
/// already uses to forward typed console input into the running server's
/// stdin (see `spawn_stdin_forwarder` / `run_server_until_stopped` in
/// main.rs) — sending a line through it is indistinguishable from someone
/// typing that line into the console themselves, which is exactly how we
/// want `say` and `stop` (no leading slash needed on the server console)
/// to be delivered. `working_dir` is where the restart sentinel goes.
///
/// `server_running` lets the scheduler check whether there's actually a
/// server to restart before doing anything (see module docs above).
pub fn spawn(
    schedule: ScheduleConfig,
    working_dir: PathBuf,
    stdin_tx: Sender<String>,
    server_running: Arc<AtomicBool>,
    webhook: Option<WebhookConfig>,
) {
    if schedule.times.is_empty() {
        return;
    }

    thread::spawn(move || {
        // Tracks the last (hour, minute) we fired for, so we don't
        // re-trigger repeatedly within the same minute (the loop polls
        // every ~20s, so a single scheduled minute is checked a few
        // times — only the first should actually fire).
        let mut last_fired: Option<(u32, u32, u64)> = None;

        loop {
            thread::sleep(Duration::from_secs(20));

            let Some((now_h, now_m)) = local_hour_minute_now() else {
                continue; // couldn't read clock this tick, just retry later
            };
            let today_key = days_since_epoch_estimate();

            let matched = schedule
                .times
                .iter()
                .any(|&(h, m)| h == now_h && m == now_m);
            if !matched {
                continue;
            }
            if last_fired == Some((now_h, now_m, today_key)) {
                continue; // already handled this exact minute
            }
            last_fired = Some((now_h, now_m, today_key));

            if !server_running.load(Ordering::SeqCst) {
                println!(
                    "[mc-daemon] scheduled restart time {now_h:02}:{now_m:02} reached, but server is asleep — skipping."
                );
                continue;
            }

            let at_str = format!("{now_h:02}:{now_m:02}");
            println!("[mc-daemon] scheduled restart time {at_str} reached.");
            webhook::notify(
                &webhook,
                webhook::Event::ScheduledRestartTriggered {
                    at: Box::leak(at_str.clone().into_boxed_str()),
                },
            );

            run_countdown_and_restart(&schedule, &working_dir, &stdin_tx, &server_running, &webhook);
        }
    });
}

/// Broadcasts warnings at each mark in WARNING_MARKS that's <=
/// schedule.warning_secs, sleeping in between, then restarts the
/// server: creates the restart sentinel and sends `stop`, so the daemon
/// relaunches it whatever the server's own `restart` command would do.
fn run_countdown_and_restart(
    schedule: &ScheduleConfig,
    working_dir: &Path,
    stdin_tx: &Sender<String>,
    server_running: &AtomicBool,
    webhook: &Option<WebhookConfig>,
) {
    let mut marks: Vec<u64> = WARNING_MARKS
        .iter()
        .copied()
        .filter(|&m| m <= schedule.warning_secs)
        .collect();
    marks.sort_unstable_by(|a, b| b.cmp(a)); // descending: warn from farthest out first
    if marks.first() != Some(&schedule.warning_secs) {
        marks.insert(0, schedule.warning_secs);
    }

    let mut previous_mark = schedule.warning_secs;
    // The very first "mark" is the full warning_secs itself, announced
    // immediately; every subsequent mark waits out the gap since the
    // previous one before announcing.
    for (i, &seconds_left) in marks.iter().enumerate() {
        if i > 0 {
            let gap = previous_mark.saturating_sub(seconds_left);
            if gap > 0 {
                thread::sleep(Duration::from_secs(gap));
            }
        }
        broadcast(stdin_tx, &format!("Server restarting in {seconds_left}s!"));
        webhook::notify(
            webhook,
            webhook::Event::ScheduledRestartWarning { seconds_left },
        );
        previous_mark = seconds_left;
    }

    // Wait out the final mark's own duration before actually restarting.
    if let Some(&last) = marks.last() {
        thread::sleep(Duration::from_secs(last));
    }

    // Stopped in the meantime: don't bring it back, and don't leave a
    // sentinel behind that would undo the next normal stop.
    if !server_running.load(Ordering::SeqCst) {
        println!("[mc-daemon] server stopped during the countdown — skipping the scheduled restart.");
        return;
    }
    // The restart sentinel makes the daemon relaunch after `stop`. Without
    // it the server would stay off, so leave it running if this fails.
    if let Err(e) = fs::write(working_dir.join(crate::SENTINEL_NAME), "") {
        eprintln!("[mc-daemon] couldn't request the scheduled restart: {e}");
        broadcast(stdin_tx, "Restart cancelled.");
        return;
    }

    broadcast(stdin_tx, "Restarting now!");
    // No leading slash: this is typed straight into the server's own
    // console stdin, same as everything else this channel carries — the
    // server console doesn't use a slash prefix for its own commands.
    let _ = stdin_tx.send("stop".to_string());
}

fn broadcast(stdin_tx: &Sender<String>, message: &str) {
    let _ = stdin_tx.send(format!("say {message}"));
}

/// Rough day-bucket counter used only to distinguish "already fired today"
/// from "a new day, allowed to fire again" without needing a real
/// calendar-date crate. Not calendar-accurate around DST transitions, but
/// only used to gate a single per-minute dedup check, so a day off by a
/// few hours near a DST boundary has no real consequence — the (h, m)
/// pair already does the actual precision matching.
fn days_since_epoch_estimate() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86400)
        .unwrap_or(0)
}
