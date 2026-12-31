//! Everything that waits for an empty server: backups, plugin update
//! checks and Chunky. One thread runs them, so they can't overlap.

use crate::{backup, chunky, updates};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(15 * 60);

pub struct Jobs {
    pub chunky_radius: Option<u64>,
    pub backups: Option<backup::Settings>,
    pub updates: Option<updates::Server>,
    pub update_hours: u64,
    pub wait_secs: u64,
    /// Fires once per `/backup` console command (see main.rs's stdin
    /// filtering). `None` when backups are disabled entirely — the
    /// console filter only wires this up when `jobs.backups.is_some()`,
    /// since there's nothing for it to trigger otherwise.
    pub manual_backup: Option<Receiver<()>>,
}

pub fn spawn(working_dir: PathBuf, jobs: Jobs, tx: Sender<String>, running: Arc<AtomicBool>) {
    if jobs.chunky_radius.is_none() && jobs.backups.is_none() && jobs.updates.is_none() {
        return;
    }
    thread::spawn(move || {
        backup::remove_partial(&working_dir);
        let update_every = Duration::from_secs(jobs.update_hours * 60 * 60);
        // Empty polls in a row before doing anything, so a quick relog
        // doesn't start and stop it.
        let empty_polls = jobs.wait_secs.div_ceil(POLL.as_secs()) as u32;
        let mut generating = false;
        let mut empty = 0;
        // Has anyone played since the last backup?
        let mut changed = true;
        let mut backup_failed: Option<Instant> = None;
        let mut checked: Option<Instant> = None;
        // Latched as soon as "/backup" is typed and cleared once the
        // backup actually starts. A manual backup runs on the very next
        // poll regardless of player count or the `empty_polls` wait that
        // gates everything else in this loop — see the `online > 0` and
        // `empty < empty_polls` checks below, both of which let a
        // pending manual request straight through.
        let mut manual_requested = false;
        loop {
            thread::sleep(POLL);
            if jobs
                .manual_backup
                .as_ref()
                .is_some_and(|rx| matches!(rx.try_recv(), Ok(())))
            {
                if jobs.backups.is_some() {
                    if !manual_requested {
                        manual_requested = true;
                        println!("[mc-daemon] backup requested — running now, even if players are online.");
                    }
                } else {
                    // Shouldn't normally happen (main.rs only wires the
                    // sender up when backups are configured), but if it
                    // does, say so instead of silently eating the signal.
                    eprintln!("[mc-daemon] /backup requested, but backups.enabled is false — ignoring.");
                }
            }
            if !running.load(Ordering::SeqCst) {
                generating = false;
                empty = 0;
                continue;
            }
            // No answer means still booting (or status is turned off).
            let Ok(online) = chunky::players_online(&working_dir) else {
                empty = 0;
                continue;
            };
            let world = chunky::world_name(&working_dir);
            if online > 0 {
                changed = true;
                if generating {
                    println!("[mc-daemon] player online, pausing Chunky.");
                    let _ = tx.send(format!("chunky pause {world}"));
                    generating = false;
                }
                // A manual "/backup" runs even with players connected, so
                // it's the one thing allowed past this point while
                // `online > 0` — everything else here (scheduled
                // backups, update checks, Chunky) still needs the server
                // empty and falls through to the `continue` below.
                if !(manual_requested && jobs.backups.is_some()) {
                    empty = 0;
                    continue;
                }
            } else {
                empty += 1;
            }
            if empty < empty_polls && !(manual_requested && jobs.backups.is_some()) {
                continue;
            }

            if let Some(settings) = &jobs.backups {
                // A manual "/backup" (latched above, as soon as it's
                // typed) takes priority over the scheduled check below
                // and, unlike it, needs neither `changed`/`backup::due`
                // nor an empty server: it runs right away, players or
                // not, per the daemon's manual-backup contract. It's
                // `backup::run`'s own `Trigger::Manual` path, not this
                // loop, that then skips the in-copy player re-check.
                let waited = backup_failed.map_or(true, |t| t.elapsed() >= RETRY);
                if manual_requested || (changed && waited && backup::due(&working_dir, settings)) {
                    let trigger = if manual_requested {
                        println!("[mc-daemon] starting the requested backup now.");
                        backup::Trigger::Manual
                    } else {
                        backup::Trigger::ScheduledIdle
                    };
                    if generating {
                        let _ = tx.send(format!("chunky pause {world}"));
                        generating = false;
                    }
                    match backup::run(&working_dir, settings, &tx, &running, trigger) {
                        Ok(path) => {
                            println!("[mc-daemon] backup saved to {}", path.display());
                            changed = false;
                            backup_failed = None;
                        }
                        Err(e) => {
                            eprintln!("[mc-daemon] backup abandoned: {e}");
                            backup_failed = Some(Instant::now());
                        }
                    }
                    manual_requested = false;
                    empty = 0;
                    // Look at the player count again before anything else.
                    continue;
                }
            }

            if let Some(server) = &jobs.updates {
                if checked.map_or(true, |t| t.elapsed() >= update_every) {
                    updates::check(&working_dir, server);
                    checked = Some(Instant::now());
                    continue;
                }
            }

            if let Some(radius) = jobs.chunky_radius {
                if !generating {
                    if let Some(command) = chunky::next_command(&working_dir, &world, radius) {
                        println!("[mc-daemon] no players online, running: {command}");
                        let _ = tx.send(command);
                        generating = true;
                    }
                }
            }
        }
    });
}