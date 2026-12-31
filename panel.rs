use crate::drive;
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::SystemTime;

pub struct PanelConfig {
    pub port: u16,
    /// Server's working directory (jar, world, plugins, logs/ all live
    /// here). File browsing/editing and log tailing are both rooted here.
    pub working_dir: PathBuf,
    /// Required to log in. Enforced at config-load time in main.rs (a
    /// panel with no password configured is disabled entirely, same
    /// pattern as web.rs's web.password).
    pub password: String,
    /// mc-daemon.toml, edited by the Settings tab.
    pub config_path: PathBuf,
}

/// Name of the cookie the browser is asked to remember.
const SESSION_COOKIE_NAME: &str = "mc_panel_session";

/// How long a session stays valid in the browser's cookie jar. Sessions
/// also all disappear on daemon restart regardless (in-memory only), so
/// this mostly just controls how long the cookie survives if the daemon
/// keeps running — a year is "don't make me log in again" territory
/// without living forever.
const SESSION_COOKIE_MAX_AGE_SECS: u64 = 60 * 60 * 24 * 365;

/// Server-side set of valid session tokens. A request is authenticated
/// if (and only if) its cookie's token is in this set. Wrapped in a
/// Mutex since multiple request-handler threads may log in or check
/// sessions concurrently.
type SessionStore = Arc<Mutex<HashSet<String>>>;

/// At most one Google Drive link attempt in flight at a time, shared
/// across every panel request thread the same way `SessionStore` is —
/// each `/api/backups/link/*` request only holds the lock for the
/// instant it needs to read or step the handle. Starting a new link
/// (POST .../link/start) replaces whatever attempt was pending, same as
/// typing `/link` again at the console does (see main.rs's own
/// independent link-handling thread, which has its own, separate
/// pending slot — the console and the panel can each have one link
/// attempt going without interfering with each other, since each talks
/// to its own device-code grant).
type LinkState = Arc<Mutex<Option<drive::LinkHandle>>>;

/// How many bytes of latest.log to return on a fresh page load if the
/// file is huge — avoids shipping a multi-hundred-MB log to the browser
/// just because the server's been up for a month. Tailing after that
/// initial load only ever sends new bytes, so this cap only affects the
/// very first fetch.
const INITIAL_LOG_TAIL_BYTES: u64 = 64 * 1024;

/// Cap on a single file read/write through the editor — this panel is for
/// configs and small text files, not for opening a world file or a
/// multi-GB log by accident.
const MAX_EDITABLE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Cap on a single upload — generous enough for a plugin jar or a
/// datapack, not so generous that someone can fill the disk through the
/// browser by accident.
const MAX_UPLOAD_FILE_BYTES: u64 = 200 * 1024 * 1024;

const BLOCKED_UPLOAD_EXTENSIONS: &[&str] = &[
    "exe", "dll", "bat", "cmd", "com", "msi", "scr",
    "zip", "7z", "rar", "tar", "gz", "tgz",
];

pub fn spawn(config: PanelConfig, stdin_tx: Sender<String>, server_running: Arc<AtomicBool>) {
    thread::spawn(move || {
        let listener = match TcpListener::bind(("0.0.0.0", config.port)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!(
                    "[mc-daemon] failed to bind admin panel on port {}: {e}",
                    config.port
                );
                eprintln!("[mc-daemon] admin panel disabled for this run.");
                return;
            }
        };
        println!(
            "[mc-daemon] admin panel listening on :{} (password-protected — still LAN/VPN/tunnel recommended)",
            config.port
        );

        let config = Arc::new(config);
        let sessions: SessionStore = Arc::new(Mutex::new(HashSet::new()));
        let link_state: LinkState = Arc::new(Mutex::new(None));

        for incoming in listener.incoming() {
            let stream = match incoming {
                Ok(s) => s,
                Err(_) => continue,
            };
            let tx = stdin_tx.clone();
            let running = server_running.clone();
            let cfg = config.clone();
            let sess = sessions.clone();
            let link = link_state.clone();
            thread::spawn(move || {
                if let Err(e) = handle_connection(stream, &cfg, &tx, &running, &sess, &link) {
                    eprintln!("[mc-daemon] admin panel request error: {e}");
                }
            });
        }
    });
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: std::collections::HashMap<String, String>,
    body: Vec<u8>,
}

fn handle_connection(
    mut stream: TcpStream,
    config: &PanelConfig,
    stdin_tx: &Sender<String>,
    server_running: &Arc<AtomicBool>,
    sessions: &SessionStore,
    link_state: &LinkState,
) -> std::io::Result<()> {
    let req = match read_request(&stream)? {
        Some(r) => r,
        None => return Ok(()),
    };

    // Routes reachable without a session: the login page itself and the
    // endpoint that checks a submitted password. Everything else below
    // this match requires a valid session cookie.
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/login") => {
            return write_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                render_login_page(None).as_bytes(),
            );
        }
        ("POST", "/login") => {
            let submitted = String::from_utf8_lossy(&req.body).trim().to_string();
            if constant_time_eq(&submitted, &config.password) {
                let token = generate_session_token();
                sessions.lock().unwrap().insert(token.clone());
                return write_redirect_with_headers(&mut stream, "/", &[set_cookie_header(&token)]);
            } else {
                return write_response(
                    &mut stream,
                    401,
                    "Unauthorized",
                    "text/html; charset=utf-8",
                    render_login_page(Some("Wrong password.")).as_bytes(),
                );
            }
        }
        ("POST", "/logout") => {
            if let Some(token) = cookie_value(&req.headers, SESSION_COOKIE_NAME) {
                sessions.lock().unwrap().remove(&token);
            }
            return write_redirect_with_headers(&mut stream, "/login", &[clear_cookie_header()]);
        }
        _ => {}
    }

    let authenticated = cookie_value(&req.headers, SESSION_COOKIE_NAME)
        .map(|token| sessions.lock().unwrap().contains(&token))
        .unwrap_or(false);

    if !authenticated {
        let is_api = req.path.starts_with("/api/");
        return if is_api {
            write_response(&mut stream, 401, "Unauthorized", "application/json", b"{\"error\":\"not logged in\"}")
        } else {
            write_redirect(&mut stream, "/login")
        };
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => write_response(
            &mut stream,
            200,
            "OK",
            "text/html; charset=utf-8",
            render_page().as_bytes(),
        ),

        ("GET", "/api/status") => {
            let running = server_running.load(Ordering::SeqCst);
            let body = format!(r#"{{"running":{}}}"#, running);
            write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
        }

        // Wakes/starts the server when it's currently asleep or stopped.
        // Sends the literal "start" line through the same stdin_tx
        // channel console typing uses — identical to typing "start" into
        // the real console (see MANUAL_WAKE_COMMANDS in main.rs). If
        // sleep mode isn't configured this line is simply ignored by
        // run_server_until_stopped (nothing is listening for manual wake
        // commands outside the sleep listener), so this endpoint is a
        // no-op rather than an error in that case. Guarded against
        // firing while already running so a double-click doesn't queue
        // up a stray "start" into the live server's stdin.
        ("POST", "/api/console/start") => {
            if server_running.load(Ordering::SeqCst) {
                let body = r#"{"error":"server is already running"}"#;
                write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
            } else {
                let _ = stdin_tx.send("start".to_string());
                write_response(&mut stream, 200, "OK", "application/json", b"{\"ok\":true}")
            }
        }

        // Returns the tail of logs/latest.log. Query params:
        //   offset=<bytes already seen by the client> (optional)
        // If offset is absent or beyond the current file size (log
        // rotated / truncated), returns up to INITIAL_LOG_TAIL_BYTES from
        // the end. Otherwise returns everything from `offset` onward, so
        // the browser can keep appending instead of re-fetching the whole
        // file on every poll.
        ("GET", "/api/console/log") => {
            let params = parse_query(&req.query);
            let requested_offset: Option<u64> =
                params.get("offset").and_then(|v| v.parse().ok());

            let log_path = config.working_dir.join("logs").join("latest.log");
            let result = read_log_tail(&log_path, requested_offset);

            match result {
                Ok((text, new_offset)) => {
                    let body = format!(
                        r#"{{"offset":{new_offset},"text":{}}}"#,
                        json_string(&text)
                    );
                    write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                }
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
                    write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                }
            }
        }

        // Body: raw text, the command line to send (no slash needed,
        // same convention as everything else feeding stdin_tx).
        ("POST", "/api/console/send") => {
            let line = String::from_utf8_lossy(&req.body).trim().to_string();
            if !line.is_empty() {
                let _ = stdin_tx.send(line);
            }
            write_response(&mut stream, 200, "OK", "application/json", b"{\"ok\":true}")
        }

        // Directory listing under working_dir. Query param: path=<rel>
        // (empty/absent = working_dir root).
        ("GET", "/api/files/list") => {
            let params = parse_query(&req.query);
            let rel = params.get("path").map(String::as_str).unwrap_or("");
            match resolve_safe_path(&config.working_dir, rel) {
                Ok(abs) => match list_dir(&config.working_dir, &abs) {
                    Ok(body) => write_response(&mut stream, 200, "OK", "application/json", body.as_bytes()),
                    Err(e) => {
                        let body = format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
                        write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                    }
                },
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_string(&e));
                    write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes())
                }
            }
        }

        // Read a file's contents. Query param: path=<rel>.
        ("GET", "/api/files/read") => {
            let params = parse_query(&req.query);
            let rel = params.get("path").cloned().unwrap_or_default();
            match resolve_safe_path(&config.working_dir, &rel) {
                Ok(abs) => match read_editable_file(&abs) {
                    Ok(text) => {
                        let body = format!(r#"{{"path":{},"content":{}}}"#, json_string(&rel), json_string(&text));
                        write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                    }
                    Err(e) => {
                        let body = format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
                        write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                    }
                },
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_string(&e));
                    write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes())
                }
            }
        }

        // Write a file's contents. Query param: path=<rel>. Body: raw
        // new content (UTF-8 text). Creates the file if it doesn't exist;
        // will NOT create new directories along the way (avoids typo'd
        // paths silently scattering new folders around the server dir).
        ("POST", "/api/files/write") => {
            let params = parse_query(&req.query);
            let rel = params.get("path").cloned().unwrap_or_default();
            match resolve_safe_path(&config.working_dir, &rel) {
                Ok(abs) => {
                    if req.body.len() as u64 > MAX_EDITABLE_FILE_BYTES {
                        let body = r#"{"error":"file too large for the editor"}"#;
                        write_response(&mut stream, 413, "Payload Too Large", "application/json", body.as_bytes())
                    } else if let Some(parent) = abs.parent() {
                        if !parent.is_dir() {
                            let body = r#"{"error":"parent directory does not exist"}"#;
                            write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes())
                        } else {
                            match fs::write(&abs, &req.body) {
                                Ok(()) => write_response(&mut stream, 200, "OK", "application/json", b"{\"ok\":true}"),
                                Err(e) => {
                                    let body = format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
                                    write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                                }
                            }
                        }
                    } else {
                        write_response(&mut stream, 400, "Bad Request", "application/json", b"{\"error\":\"invalid path\"}")
                    }
                }
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_string(&e));
                    write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes())
                }
            }
        }

        // Uploads a file into a directory under working_dir. Query
        // params: path=<rel dir> (empty/absent = working_dir root),
        // name=<filename>. Body: raw file bytes. Refuses to overwrite an
        // existing file (upload a new name, or delete first via the
        // Files tab) and refuses blocked extensions (see
        // BLOCKED_UPLOAD_EXTENSIONS) before ever touching disk.
        ("POST", "/api/files/upload") => {
            let params = parse_query(&req.query);
            let dir_rel = params.get("path").map(String::as_str).unwrap_or("");
            let name = params.get("name").cloned().unwrap_or_default();

            if name.is_empty() || name.contains('/') || name.contains('\\') {
                let body = r#"{"error":"invalid filename"}"#;
                return write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes());
            }
            if has_extension(&name, BLOCKED_UPLOAD_EXTENSIONS) {
                let body = r#"{"error":"this file type isn't allowed to be uploaded (.exe/.zip/archives etc.)"}"#;
                return write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes());
            }
            if req.body.len() as u64 > MAX_UPLOAD_FILE_BYTES {
                let body = r#"{"error":"file too large to upload"}"#;
                return write_response(&mut stream, 413, "Payload Too Large", "application/json", body.as_bytes());
            }

            let dir_abs = match resolve_safe_path(&config.working_dir, dir_rel) {
                Ok(p) => p,
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_string(&e));
                    return write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes());
                }
            };
            if !dir_abs.is_dir() {
                let body = r#"{"error":"target directory does not exist"}"#;
                return write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes());
            }

            // Re-resolve with the filename appended so the traversal
            // check also covers a maliciously crafted `name` (even
            // though the '/'/'\\' check above already blocks the
            // obvious case).
            let target_rel = if dir_rel.is_empty() {
                name.clone()
            } else {
                format!("{}/{}", dir_rel.trim_end_matches('/'), name)
            };
            match resolve_safe_path(&config.working_dir, &target_rel) {
                Ok(target_abs) => {
                    if target_abs.exists() {
                        let body = r#"{"error":"a file with that name already exists"}"#;
                        write_response(&mut stream, 409, "Conflict", "application/json", body.as_bytes())
                    } else {
                        match fs::write(&target_abs, &req.body) {
                            Ok(()) => write_response(&mut stream, 200, "OK", "application/json", b"{\"ok\":true}"),
                            Err(e) => {
                                let body = format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
                                write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                            }
                        }
                    }
                }
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_string(&e));
                    write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes())
                }
            }
        }

        // Deletes a single file (not a directory — this endpoint
        // deliberately refuses to recurse) under working_dir. Query
        // param: path=<rel>. Routed through resolve_safe_path like every
        // other files/* handler, so it can't be used to reach outside
        // working_dir any more than read/write/upload can.
        ("POST", "/api/files/delete") => {
            let params = parse_query(&req.query);
            let rel = params.get("path").cloned().unwrap_or_default();
            if rel.is_empty() {
                let body = r#"{"error":"no path given"}"#;
                return write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes());
            }
            match resolve_safe_path(&config.working_dir, &rel) {
                Ok(abs) => {
                    if !abs.exists() {
                        let body = r#"{"error":"file does not exist"}"#;
                        write_response(&mut stream, 404, "Not Found", "application/json", body.as_bytes())
                    } else if abs.is_dir() {
                        let body = r#"{"error":"refusing to delete a directory"}"#;
                        write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes())
                    } else {
                        match fs::remove_file(&abs) {
                            Ok(()) => write_response(&mut stream, 200, "OK", "application/json", b"{\"ok\":true}"),
                            Err(e) => {
                                let body = format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
                                write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                            }
                        }
                    }
                }
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_string(&e));
                    write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes())
                }
            }
        }

        ("GET", "/plugins.js") => write_response(
            &mut stream,
            200,
            "OK",
            "text/javascript; charset=utf-8",
            include_str!("plugins.js").as_bytes(),
        ),

        (method, path) if path.starts_with("/api/plugins/") => {
            let body = crate::plugins::handle(
                &config.working_dir,
                method,
                path,
                &parse_query(&req.query),
                &String::from_utf8_lossy(&req.body),
            );
            write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
        }

        // Body: software\nversion\nbuild_index (the index from an
        // /api/jar/builds response — refetched here rather than trusted
        // from the client, so the download URL always comes from this
        // request, never from whatever the browser happened to cache).
        ("POST", "/api/jar/install") => {
            let body = install_jar(&config.working_dir, &String::from_utf8_lossy(&req.body));
            write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
        }

        (method, path) if path.starts_with("/api/jar/") => {
            let body = handle_jar(
                &config.working_dir,
                method,
                path,
                &parse_query(&req.query),
            );
            write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
        }

        ("GET", "/jar.js") => write_response(
            &mut stream,
            200,
            "OK",
            "text/javascript; charset=utf-8",
            include_str!("jar.js").as_bytes(),
        ),

        // ---- Backups tab: local/Drive settings + Drive account linking ----

        // Same shape as /api/settings below, but against the dedicated
        // backup/Drive field list (settings::BACKUP_FIELDS) rather than
        // the generic one — see settings.rs's doc comment on why these
        // are split out.
        (method @ ("GET" | "POST"), "/api/backups/settings") => {
            let result = if method == "GET" {
                crate::settings::read_backup(&config.config_path)
            } else {
                crate::settings::save_backup(&config.config_path, &String::from_utf8_lossy(&req.body))
                    .map(|()| r#"{"ok":true}"#.to_string())
            };
            let body = result.unwrap_or_else(|e| format!(r#"{{"error":{}}}"#, json_string(&e)));
            write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
        }

        // Every currently linked Drive account, plus whether a link
        // attempt is in progress right now (so the UI can show the
        // code/URL again on a page reload instead of looking stuck).
        ("GET", "/api/backups/accounts") => {
            let accounts = crate::drive::linked_accounts(&config.working_dir);
            let pending = link_state.lock().unwrap();
            let pending_json = match pending.as_ref() {
                Some(handle) => format!(
                    r#"{{"user_code":{},"verification_url":{}}}"#,
                    json_string(&handle.user_code),
                    json_string(&handle.verification_url),
                ),
                None => "null".to_string(),
            };
            let items: Vec<String> = accounts.iter().map(|e| json_string(e)).collect();
            let body = format!(r#"{{"accounts":[{}],"pending":{pending_json}}}"#, items.join(","));
            write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
        }

        // Starts a new device-code link attempt (replacing any pending
        // one) and returns the code/URL to show the user. Doesn't block:
        // the actual approval is picked up later by /api/backups/link/poll
        // calls (the panel's JS polls that on an interval while a code
        // is being shown), exactly like main.rs's console /link command
        // polls the same drive.rs API on its own timer.
        ("POST", "/api/backups/link/start") => {
            match crate::drive::start_link() {
                Ok(handle) => {
                    let body = format!(
                        r#"{{"user_code":{},"verification_url":{}}}"#,
                        json_string(&handle.user_code),
                        json_string(&handle.verification_url),
                    );
                    *link_state.lock().unwrap() = Some(handle);
                    write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                }
                Err(e) => {
                    let body = format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
                    write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                }
            }
        }

        // Steps the pending link attempt (if any) forward by one poll
        // and reports where it stands. Safe to call often — poll_link
        // itself only actually hits Google once its own interval has
        // elapsed, returning "pending" the rest of the time (see its doc
        // comment) — so the browser can just poll this on a plain
        // setInterval without needing to know Google's own timing rules.
        ("GET", "/api/backups/link/poll") => {
            let mut pending = link_state.lock().unwrap();
            let Some(handle) = pending.as_mut() else {
                return write_response(&mut stream, 200, "OK", "application/json", r#"{"status":"none"}"#.as_bytes());
            };
            let body = match crate::drive::poll_link(&config.working_dir, handle) {
                crate::drive::LinkPoll::Pending => r#"{"status":"pending"}"#.to_string(),
                crate::drive::LinkPoll::Linked { email } => {
                    *pending = None;
                    format!(r#"{{"status":"linked","email":{}}}"#, json_string(&email))
                }
                crate::drive::LinkPoll::Denied => {
                    *pending = None;
                    r#"{"status":"denied"}"#.to_string()
                }
                crate::drive::LinkPoll::Expired => {
                    *pending = None;
                    r#"{"status":"expired"}"#.to_string()
                }
                crate::drive::LinkPoll::Error(e) => {
                    *pending = None;
                    format!(r#"{{"status":"error","message":{}}}"#, json_string(&e))
                }
            };
            write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
        }

        // Cancels a link attempt that's in progress without waiting for
        // it to expire on its own (e.g. the user closed the tab they
        // were approving it in and wants a fresh code).
        ("POST", "/api/backups/link/cancel") => {
            *link_state.lock().unwrap() = None;
            write_response(&mut stream, 200, "OK", "application/json", b"{\"ok\":true}")
        }

        // Body: raw text, the account's email to unlink.
        ("POST", "/api/backups/unlink") => {
            let email = String::from_utf8_lossy(&req.body).trim().to_string();
            if email.is_empty() {
                let body = r#"{"error":"no account given"}"#;
                write_response(&mut stream, 400, "Bad Request", "application/json", body.as_bytes())
            } else if !crate::drive::is_linked(&config.working_dir, &email) {
                let body = r#"{"error":"that account isn't linked"}"#;
                write_response(&mut stream, 404, "Not Found", "application/json", body.as_bytes())
            } else {
                match crate::drive::unlink(&config.working_dir, &email) {
                    Ok(()) => write_response(&mut stream, 200, "OK", "application/json", b"{\"ok\":true}"),
                    Err(e) => {
                        let body = format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
                        write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
                    }
                }
            }
        }

        (method @ ("GET" | "POST"), "/api/settings") => {
            let result = if method == "GET" {
                crate::settings::read(&config.config_path)
            } else {
                crate::settings::save(&config.config_path, &String::from_utf8_lossy(&req.body))
                    .map(|()| r#"{"ok":true}"#.to_string())
            };
            let body = result.unwrap_or_else(|e| format!(r#"{{"error":{}}}"#, json_string(&e)));
            write_response(&mut stream, 200, "OK", "application/json", body.as_bytes())
        }

        _ => write_response(&mut stream, 404, "Not Found", "text/plain; charset=utf-8", b"not found"),
    }
}

/// Answers `/api/jar/*`: browsing available server software/versions/
/// builds, what's currently staged, and triggering an install. Mirrors
/// `plugins::handle`'s shape (one match on method+subpath, JSON string
/// in, JSON string out) for consistency, but lives in panel.rs rather
/// than its own handler module since it's a thin shim over
/// `jarsource.rs`'s actual lookups.
fn handle_jar(
    working_dir: &Path,
    method: &str,
    path: &str,
    query: &std::collections::HashMap<String, String>,
) -> String {
    let param = |key: &str| query.get(key).map(String::as_str).unwrap_or("");
    let fail = |e: &dyn std::fmt::Display| format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));

    match (method, path.trim_start_matches("/api/jar/")) {
        ("GET", "softwares") => {
            let items: Vec<String> = crate::jarsource::SOFTWARES
                .iter()
                .map(|s| json_string(s))
                .collect();
            format!(r#"{{"softwares":[{}]}}"#, items.join(","))
        }

        ("GET", "versions") => {
            let software = param("software");
            if !crate::jarsource::valid_software(software) {
                return fail(&"unknown software");
            }
            match crate::jarsource::versions(software) {
                Ok(versions) => {
                    let items: Vec<String> = versions
                        .iter()
                        .map(|v| format!(r#"{{"id":{},"label":{}}}"#, json_string(&v.id), json_string(&v.label)))
                        .collect();
                    format!(r#"{{"versions":[{}]}}"#, items.join(","))
                }
                Err(e) => fail(&e),
            }
        }

        ("GET", "builds") => {
            let software = param("software");
            let version = param("version");
            if !crate::jarsource::valid_software(software) {
                return fail(&"unknown software");
            }
            match crate::jarsource::builds(software, version) {
                Ok(builds) => {
                    let items: Vec<String> = builds
                        .iter()
                        .enumerate()
                        .map(|(i, b)| {
                            format!(
                                r#"{{"index":{i},"label":{},"channel":{},"file_name":{}}}"#,
                                json_string(&b.label),
                                json_string(&b.channel),
                                json_string(&b.file_name),
                            )
                        })
                        .collect();
                    format!(r#"{{"builds":[{}]}}"#, items.join(","))
                }
                Err(e) => fail(&e),
            }
        }

        ("GET", "staged") => match crate::jarsource::staged_info(working_dir) {
            Some((file_name, software, version, build_label)) => format!(
                r#"{{"staged":true,"file_name":{},"software":{},"version":{},"build":{}}}"#,
                json_string(&file_name),
                json_string(&software),
                json_string(&version),
                json_string(&build_label),
            ),
            None => r#"{"staged":false}"#.to_string(),
        },

        ("POST", "discard") => {
            crate::jarsource::discard_staged(working_dir);
            r#"{"ok":true}"#.to_string()
        }

        _ => fail(&"unknown request"),
    }
}

/// Handles `POST /api/jar/install`, whose parameters arrive in the body
/// (software/version/build index, one per line) rather than the query
/// string, matching the convention `plugins.rs` already uses for its
/// POST endpoints. Called from `handle_connection` directly (see the
/// `/api/jar/install` route) rather than from `handle_jar` above, since
/// `handle_jar` only sees the query string.
fn install_jar(working_dir: &Path, body: &str) -> String {
    let fail = |e: &dyn std::fmt::Display| format!(r#"{{"error":{}}}"#, json_string(&e.to_string()));
    let mut lines = body.lines();
    let software = lines.next().unwrap_or("").trim();
    let version = lines.next().unwrap_or("").trim();
    let index: usize = match lines.next().unwrap_or("").trim().parse() {
        Ok(i) => i,
        Err(_) => return fail(&"bad build index"),
    };
    if !crate::jarsource::valid_software(software) {
        return fail(&"unknown software");
    }
    let builds = match crate::jarsource::builds(software, version) {
        Ok(b) => b,
        Err(e) => return fail(&e),
    };
    let Some(build) = builds.get(index) else {
        return fail(&"that build is no longer listed — refresh and try again");
    };
    match crate::jarsource::stage(working_dir, software, version, build) {
        Ok(file_name) => format!(
            r#"{{"ok":true,"message":{}}}"#,
            json_string(&format!(
                "{file_name} staged — it replaces the running jar at the next restart"
            ))
        ),
        Err(e) => fail(&e),
    }
}

fn read_request(stream: &TcpStream) -> std::io::Result<Option<Request>> {
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(None);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let full_path = parts.next().unwrap_or("/").to_string();
    let (path, query) = match full_path.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (full_path, String::new()),
    };

    let mut headers = std::collections::HashMap::new();
    let mut content_length: usize = 0;
    loop {
        let mut header_line = String::new();
        if reader.read_line(&mut header_line)? == 0 {
            break;
        }
        let trimmed = header_line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.insert(name, value);
        }
    }

    // Cap request body size. The editor's write endpoint only ever needs
    // to carry small text files (see MAX_EDITABLE_FILE_BYTES); the
    // upload endpoint needs headroom for plugin jars and similar, so it
    // gets its own, larger cap (see MAX_UPLOAD_FILE_BYTES). Everything
    // else uses the small cap — command lines, login passwords, and
    // query-driven reads never have a body worth mentioning.
    let cap = if path == "/api/files/upload" {
        MAX_UPLOAD_FILE_BYTES as usize + 4096
    } else {
        MAX_EDITABLE_FILE_BYTES as usize + 4096
    };
    let content_length = content_length.min(cap);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    Ok(Some(Request {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn write_response(
    stream: &mut TcpStream,
    status_code: u16,
    status_text: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_response_with_headers(stream, status_code, status_text, content_type, body, &[])
}

/// Same as `write_response` but with extra raw header lines (each a full
/// "Name: value" string, no trailing \r\n) inserted before the blank
/// line — used for `Set-Cookie` and `Location`.
fn write_response_with_headers(
    stream: &mut TcpStream,
    status_code: u16,
    status_text: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &[String],
) -> std::io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status_code} {status_text}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        body.len(),
    );
    for h in extra_headers {
        header.push_str(h);
        header.push_str("\r\n");
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)
}

/// Sends a 302 redirect to `location` with no cookie changes.
fn write_redirect(stream: &mut TcpStream, location: &str) -> std::io::Result<()> {
    write_redirect_with_headers(stream, location, &[])
}

/// Sends a 302 redirect to `location` plus extra headers (e.g. a
/// Set-Cookie for login, or the cookie-clearing header for logout).
fn write_redirect_with_headers(
    stream: &mut TcpStream,
    location: &str,
    extra_headers: &[String],
) -> std::io::Result<()> {
    let mut headers = vec![format!("Location: {location}")];
    headers.extend_from_slice(extra_headers);
    write_response_with_headers(stream, 302, "Found", "text/plain; charset=utf-8", b"", &headers)
}

/// Builds the `Set-Cookie` header that hands a freshly-created session
/// token to the browser. `HttpOnly` keeps it out of reach of any JS
/// running on the page (not that this panel's own JS would want it, but
/// defense in depth); `SameSite=Lax` blocks the cookie being sent along
/// with cross-site POSTs. No `Secure` flag — see module docs on why.
fn set_cookie_header(token: &str) -> String {
    format!(
        "Set-Cookie: {SESSION_COOKIE_NAME}={token}; Path=/; Max-Age={SESSION_COOKIE_MAX_AGE_SECS}; HttpOnly; SameSite=Lax"
    )
}

/// Overwrites the cookie with an already-expired one, which is the
/// standard way to make a browser drop a cookie (there's no "unset"
/// verb in the cookie spec).
fn clear_cookie_header() -> String {
    format!("Set-Cookie: {SESSION_COOKIE_NAME}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax")
}

/// Pulls a single named cookie's value out of a request's Cookie header
/// (which can carry several `name=value` pairs separated by `; `).
fn cookie_value(headers: &std::collections::HashMap<String, String>, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?;
    for pair in raw.split(';') {
        let pair = pair.trim();
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Calls into `advapi32.dll`'s `SystemFunction036` — the actual export
/// name behind the commonly-referenced `RtlGenRandom` — to fill 32 bytes
/// with cryptographically strong random data. This is the same function
/// Rust's own `getrandom`/`rand` crates use under the hood on Windows;
/// calling it directly via FFI avoids needing either dependency. Exposed
/// by Windows XP onward, so this works unmodified on Windows 11.
#[cfg(windows)]
fn windows_random_bytes() -> Option<[u8; 32]> {
    #[link(name = "advapi32")]
    extern "system" {
        #[link_name = "SystemFunction036"]
        fn RtlGenRandom(buf: *mut u8, len: u32) -> u8;
    }
    let mut buf = [0u8; 32];
    let ok = unsafe { RtlGenRandom(buf.as_mut_ptr(), buf.len() as u32) };
    // Returns a BOOLEAN (nonzero = success), not a normal Win32 BOOL —
    // matches the docs' calling convention for this specific export.
    if ok != 0 {
        Some(buf)
    } else {
        None
    }
}

/// Generates a session token from the OS's own randomness source:
/// `/dev/urandom` on Unix, `RtlGenRandom` (exported as
/// `SystemFunction036`) from advapi32.dll on Windows — both are real
/// CSPRNGs, called directly via FFI so this stays dependency-free rather
/// than needing the `getrandom` crate. 32 bytes hex-encoded = 256 bits
/// of entropy, the same order of magnitude a real session-cookie
/// framework would use.
fn generate_session_token() -> String {
    #[cfg(unix)]
    {
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 32];
            if f.read_exact(&mut buf).is_ok() {
                return buf.iter().map(|b| format!("{:02x}", b)).collect();
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(buf) = windows_random_bytes() {
            return buf.iter().map(|b| format!("{:02x}", b)).collect();
        }
    }
    // Last-resort fallback if the OS RNG call above somehow failed (both
    // paths above return before reaching here in the normal case). Mixes
    // several independent, hard-to-observe sources rather than a single
    // predictable counter — weaker than a real CSPRNG, but only ever
    // exercised if the platform's own RNG API call fails.
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    SystemTime::now().hash(&mut hasher);
    thread::current().id().hash(&mut hasher);
    (&hasher as *const _ as usize).hash(&mut hasher);
    let mut token = String::new();
    // Chain several rounds so the output is longer than one u64's worth
    // of hex, each round folding in the previous digest.
    let mut h = hasher.finish();
    for _ in 0..4 {
        token.push_str(&format!("{:016x}", h));
        let mut next = DefaultHasher::new();
        h.hash(&mut next);
        SystemTime::now().hash(&mut next);
        h = next.finish();
    }
    token
}

/// Minimal `a=b&c=d` query-string parser with percent-decoding. Good
/// enough for this panel's handful of single-value params.
fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        map.insert(percent_decode(key), percent_decode(value));
    }
    map
}

fn percent_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '+' => out.push(' '),
            '%' => {
                let hex: String = chars.by_ref().take(2).collect();
                if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                    out.push(byte as char);
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// Resolves a user-supplied relative path against `working_dir`, refusing
/// anything that would escape it (`..` components, absolute paths,
/// symlink tricks). Returns the absolute path on success.
///
/// This is the ONLY thing standing between "browse my server config" and
/// "read/write arbitrary files on this machine" — every files/* handler
/// must route through this before touching disk.
fn resolve_safe_path(working_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.trim_start_matches('/');
    let candidate = working_dir.join(rel);

    // Reject any path containing a `..` component outright, before even
    // touching the filesystem — cheap and catches the common case.
    for component in Path::new(rel).components() {
        if matches!(component, Component::ParentDir) {
            return Err("path escapes working directory".to_string());
        }
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            return Err("absolute paths not allowed".to_string());
        }
    }

    // Canonicalize both sides and check containment, to also catch
    // symlinks inside working_dir that point outside it. If the target
    // doesn't exist yet (e.g. a new file about to be written),
    // canonicalize the parent directory instead.
    let root = working_dir
        .canonicalize()
        .map_err(|e| format!("cannot resolve working dir: {e}"))?;

    let check_target = if candidate.exists() {
        candidate.clone()
    } else {
        match candidate.parent() {
            Some(p) if p.exists() => p.to_path_buf(),
            _ => return Err("parent directory does not exist".to_string()),
        }
    };

    let canonical = check_target
        .canonicalize()
        .map_err(|e| format!("cannot resolve path: {e}"))?;

    if !canonical.starts_with(&root) {
        return Err("path escapes working directory".to_string());
    }

    Ok(candidate)
}

/// Extensions the file editor refuses to open — compiled/binary/archive
/// formats that are either huge (world data, jars), meaningless as text
/// (a .jar is a zip; decoding it as UTF-8 and dumping it into a
/// <textarea> is how you freeze a browser tab), or just not something
/// you'd want to hand-edit as text. The directory listing still shows
/// these (so you can see they exist / delete-and-reupload them) but
/// greys them out instead of letting the click-to-open path reach them.
const NON_EDITABLE_EXTENSIONS: &[&str] = &[
    "jar", "zip", "gz", "tar", "7z", "rar",
    "class", "exe", "dll", "so", "dylib",
    "png", "jpg", "jpeg", "gif", "ico", "bmp", "webp",
    "mca", "dat", "dat_old", // world/region/player data
];

fn has_extension(name: &str, exts: &[&str]) -> bool {
    match name.rsplit_once('.') {
        Some((_, ext)) => exts.iter().any(|e| e.eq_ignore_ascii_case(ext)),
        None => false,
    }
}

fn list_dir(working_dir: &Path, abs: &Path) -> std::io::Result<String> {
    if !abs.is_dir() {
        return Ok(r#"{"error":"not a directory"}"#.to_string());
    }
    let mut entries: Vec<(String, bool)> = Vec::new();
    for entry in fs::read_dir(abs)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push((name, is_dir));
    }
    entries.sort_by(|a, b| match (a.1, b.1) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.0.to_lowercase().cmp(&b.0.to_lowercase()),
    });

    let rel_dir = abs.strip_prefix(working_dir).unwrap_or(abs);
    let items: Vec<String> = entries
        .iter()
        .map(|(name, is_dir)| {
            let editable = *is_dir || !has_extension(name, NON_EDITABLE_EXTENSIONS);
            format!(
                r#"{{"name":{},"is_dir":{},"editable":{}}}"#,
                json_string(name),
                is_dir,
                editable,
            )
        })
        .collect();

    Ok(format!(
        r#"{{"path":{},"entries":[{}]}}"#,
        json_string(&rel_dir.to_string_lossy().replace('\\', "/")),
        items.join(",")
    ))
}

fn read_editable_file(abs: &Path) -> std::io::Result<String> {
    if let Some(name) = abs.file_name().and_then(|n| n.to_str()) {
        if has_extension(name, NON_EDITABLE_EXTENSIONS) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "this file type isn't opened in the text editor (binary/archive format)",
            ));
        }
    }
    let metadata = fs::metadata(abs)?;
    if metadata.len() > MAX_EDITABLE_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file too large for the editor",
        ));
    }
    let bytes = fs::read(abs)?;
    // Even within the size cap and past the extension check, refuse
    // content containing NUL bytes — a strong, cheap signal that this is
    // binary data someone renamed/mis-extensioned rather than real text.
    // Decoding and rendering that in a <textarea> is exactly what caused
    // the freeze this check exists to prevent.
    if bytes.contains(&0u8) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file looks like binary data, not text — refusing to open it in the editor",
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

/// Reads new bytes appended to the log since `offset`. If `offset` is
/// `None` or points past the current end of file (log rotated/replaced
/// since the client last saw it), falls back to returning just the tail
/// (last INITIAL_LOG_TAIL_BYTES) instead. Returns (text, new_offset) so
/// the caller can pass `new_offset` back in as `offset` on the next poll.
fn read_log_tail(path: &Path, offset: Option<u64>) -> std::io::Result<(String, u64)> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();

    let start = match offset {
        Some(o) if o <= len => o,
        _ => len.saturating_sub(INITIAL_LOG_TAIL_BYTES),
    };

    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf)?;

    Ok((String::from_utf8_lossy(&buf).to_string(), len))
}

/// Not a cryptographic-grade constant-time comparison (Rust's stdlib
/// doesn't give us one without a crate), but it does avoid the most
/// obvious early-return timing tell of a naive `==` on strings of
/// differing content. Same approach as web.rs's password check.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Escapes a string as a JSON string literal, including the surrounding
/// quotes. Hand-rolled since this project avoids a JSON dependency.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_login_page(message: Option<&str>) -> String {
    let message_html = match message {
        Some(m) => format!(r#"<p class="message">{}</p>"#, html_escape(m)),
        None => String::new(),
    };
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>mc-daemon admin panel — log in</title>
<style>
  body {{
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    background: #1e1f22; color: #dbdee1;
    display: flex; align-items: center; justify-content: center;
    min-height: 100vh; margin: 0;
  }}
  .card {{
    background: #2b2d31; border-radius: 12px; padding: 32px; width: 320px;
    box-shadow: 0 8px 24px rgba(0,0,0,0.4);
  }}
  h1 {{ font-size: 18px; margin: 0 0 20px; }}
  input[type="password"] {{
    width: 100%; box-sizing: border-box; padding: 10px 12px; border-radius: 8px;
    border: 1px solid #1e1f22; background: #1e1f22; color: #dbdee1;
    font-size: 14px; margin-bottom: 12px;
  }}
  button {{
    width: 100%; padding: 10px 12px; border-radius: 8px; border: none;
    background: #5865F2; color: white; font-size: 14px; font-weight: 600; cursor: pointer;
  }}
  .message {{ font-size: 13px; color: #f0b132; margin-top: 12px; }}
  .note {{ font-size: 11px; color: #99AAB5; margin-top: 16px; line-height: 1.5; }}
</style>
</head>
<body>
  <div class="card">
    <h1>mc-daemon admin panel</h1>
    <form method="POST" action="/login">
      <input type="password" name="password" id="pw" placeholder="Password" required autofocus>
      <button type="submit">Log in</button>
    </form>
    {message_html}
    <p class="note">Your browser will remember this login via a cookie until you log out or the daemon restarts.</p>
  </div>
<script>
// Sent as a raw POST body (not a form-encoded field) to match the
// server's parsing — see /api/console/send for the same convention.
document.querySelector('form').addEventListener('submit', async (e) => {{
  e.preventDefault();
  const pw = document.getElementById('pw').value;
  const r = await fetch('/login', {{ method: 'POST', body: pw, redirect: 'manual' }});
  // opaqueredirect (status 0) means the browser saw our 302 and set the
  // cookie from it — safe to just navigate now. A real 401 comes through
  // as a normal readable response with the "wrong password" HTML.
  if (r.type === 'opaqueredirect' || r.ok) {{
    window.location = '/';
  }} else {{
    document.body.innerHTML = await r.text();
  }}
}});
</script>
</body>
</html>"#
    )
}

fn render_page() -> String {
    r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>mc-daemon admin panel</title>
<style>
  * { box-sizing: border-box; }
  body {
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    background: #1e1f22;
    color: #dbdee1;
    margin: 0;
    height: 100vh;
    display: flex;
    flex-direction: column;
  }
  header {
    display: flex;
    align-items: center;
    gap: 16px;
    padding: 12px 20px;
    background: #2b2d31;
    border-bottom: 1px solid #1e1f22;
  }
  header h1 { font-size: 16px; margin: 0; }
  .status { display: inline-flex; align-items: center; gap: 6px; font-size: 13px; }
  .dot { width: 8px; height: 8px; border-radius: 50%; background: #99AAB5; }
  .dot.running { background: #57F287; }
  #start-btn {
    background: #23A55A; border: none; color: white; padding: 6px 14px;
    border-radius: 6px; font-size: 12px; font-weight: 600; cursor: pointer;
  }
  #start-btn:hover { background: #1e8e4d; }
  #start-btn:disabled { background: #35373c; color: #62666d; cursor: default; }
  .warn-btn {
    margin-left: auto; background: none; border: 1px solid #4a4d53; color: #99AAB5;
    padding: 6px 12px; border-radius: 6px; font-size: 12px; cursor: pointer;
  }
  .warn-btn:hover { background: #35373c; color: #dbdee1; }
  nav {
    display: flex;
    gap: 4px;
    padding: 8px 20px 0;
    background: #2b2d31;
  }
  nav button {
    background: none; border: none; color: #99AAB5; padding: 8px 16px;
    cursor: pointer; font-size: 13px; border-bottom: 2px solid transparent;
  }
  nav button.active { color: #fff; border-bottom-color: #5865F2; }
  main { flex: 1; display: flex; overflow: hidden; }
  .tab { flex: 1; display: none; flex-direction: column; overflow: hidden; padding: 16px 20px; }
  .tab.active { display: flex; }
  #settings-form { flex: 1; overflow-y: auto; }
  #settings-form h3 { font-size: 14px; margin: 16px 0 8px; }
  #settings-form label { display: flex; flex-wrap: wrap; gap: 8px; margin-bottom: 8px; font-size: 13px; }
  #settings-form label span { flex: 0 0 280px; }
  #settings-form input, #settings-form select { flex: 1; min-width: 180px; max-width: 520px; background: #2b2d31; color: #dbdee1; border: 1px solid #4a4d53; border-radius: 6px; padding: 6px 8px; }
  .settings-bar { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; padding: 8px 0; font-size: 12px; }
  .settings-bar button { background: #35373c; color: #dbdee1; border: 1px solid #4a4d53; border-radius: 6px; padding: 6px 14px; cursor: pointer; }

  #console-log {
    flex: 1;
    background: #111214;
    border-radius: 8px;
    padding: 12px;
    overflow-y: auto;
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 12.5px;
    white-space: pre-wrap;
    word-break: break-all;
  }
  .console-input-row { display: flex; gap: 8px; margin-top: 10px; }
  .console-input-row input {
    flex: 1; background: #1e1f22; border: 1px solid #35373c; border-radius: 6px;
    color: #dbdee1; padding: 10px 12px; font-family: ui-monospace, monospace; font-size: 13px;
  }
  .console-input-row button, .toolbar button {
    background: #5865F2; border: none; border-radius: 6px; color: white;
    padding: 10px 16px; font-size: 13px; font-weight: 600; cursor: pointer;
  }
  .console-input-row button:hover, .toolbar button:hover { background: #4752c4; }

  .files-layout { flex: 1; display: flex; gap: 16px; overflow: hidden; }
  .tree-pane { width: 280px; display: flex; flex-direction: column; overflow: hidden; }
  .tree-toolbar { display: flex; align-items: center; gap: 8px; margin-bottom: 8px; }
  .tree-toolbar button {
    background: #35373c; border: none; border-radius: 6px; color: #dbdee1;
    padding: 8px 12px; font-size: 12.5px; cursor: pointer;
  }
  .tree-toolbar button:hover { background: #43454b; }
  #upload-status { font-size: 12px; color: #99AAB5; }
  #upload-status.error { color: #ED4245; }
  #upload-status.ok { color: #57F287; }
  #file-tree {
    flex: 1; width: 280px; background: #111214; border-radius: 8px; padding: 8px;
    overflow-y: auto; font-size: 13px;
  }
  #file-tree div { padding: 4px 8px; border-radius: 4px; cursor: pointer; white-space: nowrap; }
  #file-tree div:hover { background: #2b2d31; }
  #file-tree div.dir::before { content: "📁 "; }
  #file-tree div.file::before { content: "📄 "; }
  #file-tree div.up { color: #99AAB5; }
  #file-tree div.not-editable { color: #62666d; cursor: default; }
  #file-tree div.not-editable:hover { background: none; }

  #ctx-menu {
    position: fixed; display: none; background: #2b2d31; border: 1px solid #1e1f22;
    border-radius: 6px; padding: 4px; box-shadow: 0 4px 12px rgba(0,0,0,0.4);
    z-index: 100; font-size: 13px; min-width: 140px;
  }
  #ctx-menu div {
    padding: 6px 10px; border-radius: 4px; cursor: pointer; color: #dbdee1; white-space: nowrap;
  }
  #ctx-menu div:hover { background: #ED4245; color: white; }

  .editor-pane { flex: 1; display: flex; flex-direction: column; overflow: hidden; }
  .toolbar { display: flex; align-items: center; gap: 10px; margin-bottom: 8px; }
  #current-path { font-size: 12.5px; color: #99AAB5; font-family: ui-monospace, monospace; }
  #save-status { font-size: 12px; color: #57F287; }
  #editor {
    flex: 1; background: #111214; border-radius: 8px; border: 1px solid #35373c;
    color: #dbdee1; padding: 12px; font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 13px; resize: none; outline: none;
  }

</style>
</head>
<body>
  <header>
    <h1>mc-daemon admin panel</h1>
    <div class="status"><span class="dot" id="status-dot"></span><span id="status-text">checking...</span></div>
    <button id="start-btn" style="display:none;">Start server</button>
    <button id="logout-btn" class="warn-btn">Log out</button>
  </header>
  <nav>
    <button class="tab-btn active" data-tab="console">Console</button>
    <button class="tab-btn" data-tab="files">Files</button>
    <button class="tab-btn" data-tab="plugins">Plugins</button>
    <button class="tab-btn" data-tab="jar">Server Jar</button>
    <button class="tab-btn" data-tab="backups">Backups</button>
    <button class="tab-btn" data-tab="settings">Settings</button>
  </nav>
  <main>
    <div class="tab active" id="tab-console">
      <div id="console-log">loading log…</div>
      <div class="console-input-row">
        <input id="console-input" type="text" placeholder="Type a command and press Enter (no leading slash)" autocomplete="off">
        <button id="console-send">Send</button>
      </div>
    </div>
    <div class="tab" id="tab-files">
      <div class="files-layout">
        <div class="tree-pane">
          <div class="tree-toolbar">
            <button id="upload-btn">Upload here</button>
            <input type="file" id="upload-input" style="display:none">
            <span id="upload-status"></span>
          </div>
          <div id="file-tree">loading…</div>
          <div id="ctx-menu"><div id="ctx-delete">Delete</div></div>
        </div>
        <div class="editor-pane">
          <div class="toolbar">
            <span id="current-path">no file open</span>
            <button id="save-btn" disabled>Save</button>
            <span id="save-status"></span>
          </div>
          <textarea id="editor" placeholder="Select a file to edit" disabled></textarea>
        </div>
      </div>
    </div>
    <div class="tab" id="tab-settings">
      <div id="settings-form">loading…</div>
      <div class="settings-bar">
        <button id="settings-save">Save</button>
        <span id="settings-note">Changes apply after you restart mc-daemon. Blank means default.</span>
      </div>
    </div>
    <div class="tab" id="tab-plugins"></div>
    <div class="tab" id="tab-jar"></div>
    <div class="tab" id="tab-backups">
      <h3 style="font-size:14px;margin:0 0 8px;">Google Drive accounts</h3>
      <div id="backups-accounts">loading…</div>
      <div class="settings-bar">
        <button id="backups-link-btn">Link a new account</button>
      </div>
      <div id="backups-link-box" style="display:none;"></div>
      <h3 style="font-size:14px;margin:20px 0 8px;">Backup settings</h3>
      <div id="backups-settings-form">loading…</div>
      <div class="settings-bar">
        <button id="backups-settings-save">Save</button>
        <span id="backups-settings-note">Changes apply after you restart mc-daemon. Blank means default.</span>
      </div>
    </div>
  </main>

<script>
// ---- tabs ----
document.querySelectorAll('.tab-btn').forEach(btn => {
  btn.addEventListener('click', () => {
    document.querySelectorAll('.tab-btn').forEach(b => b.classList.remove('active'));
    document.querySelectorAll('.tab').forEach(t => t.classList.remove('active'));
    btn.classList.add('active');
    document.getElementById('tab-' + btn.dataset.tab).classList.add('active');
  });
});

// ---- logout ----
document.getElementById('logout-btn').addEventListener('click', async () => {
  await fetch('/logout', { method: 'POST' });
  window.location = '/login';
});

// ---- status ----
const startBtn = document.getElementById('start-btn');
let starting = false;

async function pollStatus() {
  try {
    const r = await fetch('/api/status');
    if (r.status === 401) { window.location = '/login'; return; }
    const data = await r.json();
    document.getElementById('status-dot').classList.toggle('running', data.running);
    document.getElementById('status-text').textContent = data.running ? 'Running' : 'Asleep';
    if (data.running) {
      starting = false;
      startBtn.style.display = 'none';
    } else if (!starting) {
      startBtn.style.display = '';
      startBtn.disabled = false;
      startBtn.textContent = 'Start server';
    }
  } catch (e) { /* ignore transient errors */ }
}
pollStatus();
setInterval(pollStatus, 5000);

startBtn.addEventListener('click', async () => {
  starting = true;
  startBtn.disabled = true;
  startBtn.textContent = 'Starting…';
  try {
    const r = await fetch('/api/console/start', { method: 'POST' });
    const data = await r.json();
    if (data.error) {
      starting = false;
      startBtn.disabled = false;
      startBtn.textContent = 'Start server';
      alert(data.error);
    }
    // On success, leave the button disabled/"Starting…" — pollStatus()
    // will hide it once /api/status reports running:true. If it's still
    // not running after a while (e.g. sleep mode isn't configured, so
    // this was a no-op), let the user try again rather than leaving the
    // button stuck forever.
    setTimeout(() => {
      if (starting) {
        starting = false;
        startBtn.disabled = false;
        startBtn.textContent = 'Start server';
      }
    }, 30000);
  } catch (e) {
    starting = false;
    startBtn.disabled = false;
    startBtn.textContent = 'Start server';
  }
});
// ---- console ----
let logOffset = null;
const logEl = document.getElementById('console-log');

async function pollLog() {
  try {
    const url = logOffset === null ? '/api/console/log' : ('/api/console/log?offset=' + logOffset);
    const r = await fetch(url);
    const data = await r.json();
    if (data.error) {
      if (logOffset === null) logEl.textContent = '(' + data.error + ' — waiting for the server to create logs/latest.log)';
      return;
    }
    const wasAtBottom = logEl.scrollTop + logEl.clientHeight >= logEl.scrollHeight - 20;
    if (logOffset === null) {
      logEl.textContent = data.text;
    } else if (data.text.length > 0) {
      logEl.textContent += data.text;
    }
    logOffset = data.offset;
    if (wasAtBottom) logEl.scrollTop = logEl.scrollHeight;
  } catch (e) { /* ignore transient errors */ }
}
pollLog();
setInterval(pollLog, 2000);

async function sendCommand() {
  const input = document.getElementById('console-input');
  const line = input.value.trim();
  if (!line) return;
  input.value = '';
  await fetch('/api/console/send', { method: 'POST', body: line });
  setTimeout(pollLog, 300);
}
document.getElementById('console-send').addEventListener('click', sendCommand);
document.getElementById('console-input').addEventListener('keydown', e => {
  if (e.key === 'Enter') sendCommand();
});

// ---- files ----
const treeEl = document.getElementById('file-tree');
const editorEl = document.getElementById('editor');
const currentPathEl = document.getElementById('current-path');
const saveBtn = document.getElementById('save-btn');
const saveStatusEl = document.getElementById('save-status');
let currentDir = '';
let currentFile = null;

async function loadDir(path) {
  const r = await fetch('/api/files/list?path=' + encodeURIComponent(path));
  const data = await r.json();
  if (data.error) { treeEl.textContent = data.error; return; }
  currentDir = data.path;
  treeEl.innerHTML = '';
  if (currentDir !== '') {
    const up = document.createElement('div');
    up.className = 'up';
    up.textContent = '.. (up)';
    const parent = currentDir.split('/').slice(0, -1).join('/');
    up.addEventListener('click', () => loadDir(parent));
    treeEl.appendChild(up);
  }
  data.entries.forEach(entry => {
    const div = document.createElement('div');
    div.className = entry.is_dir ? 'dir' : 'file';
    div.textContent = entry.name;
    const childPath = currentDir ? currentDir + '/' + entry.name : entry.name;
    if (entry.is_dir) {
      div.addEventListener('click', () => loadDir(childPath));
    } else {
      if (entry.editable) {
        div.addEventListener('click', () => openFile(childPath));
      } else {
        div.classList.add('not-editable');
        div.title = 'This file type isn\'t opened in the text editor';
      }
      // Right-click to delete. Only wired up for files, not directories
      // — the backend refuses to delete directories too, but keeping it
      // out of the UI for dirs avoids a pointless round trip.
      div.addEventListener('contextmenu', (e) => {
        e.preventDefault();
        showCtxMenu(e.clientX, e.clientY, childPath);
      });
    }
    treeEl.appendChild(div);
  });
}

async function openFile(path) {
  const r = await fetch('/api/files/read?path=' + encodeURIComponent(path));
  const data = await r.json();
  if (data.error) { alert(data.error); return; }
  currentFile = data.path;
  editorEl.value = data.content;
  editorEl.disabled = false;
  saveBtn.disabled = false;
  currentPathEl.textContent = currentFile;
  saveStatusEl.textContent = '';
}

// ---- right-click delete ----
const ctxMenuEl = document.getElementById('ctx-menu');
const ctxDeleteEl = document.getElementById('ctx-delete');
let ctxTargetPath = null;

function showCtxMenu(x, y, path) {
  ctxTargetPath = path;
  ctxMenuEl.style.left = x + 'px';
  ctxMenuEl.style.top = y + 'px';
  ctxMenuEl.style.display = 'block';
}
function hideCtxMenu() {
  ctxMenuEl.style.display = 'none';
  ctxTargetPath = null;
}
document.addEventListener('click', hideCtxMenu);
document.addEventListener('scroll', hideCtxMenu, true);

ctxDeleteEl.addEventListener('click', async (e) => {
  e.stopPropagation();
  const path = ctxTargetPath;
  hideCtxMenu();
  if (!path) return;
  if (!confirm('Delete "' + path + '"? This cannot be undone.')) return;
  try {
    const r = await fetch('/api/files/delete?path=' + encodeURIComponent(path), { method: 'POST' });
    const data = await r.json();
    if (data.error) {
      alert('Delete failed: ' + data.error);
    } else {
      if (currentFile === path) {
        currentFile = null;
        editorEl.value = '';
        editorEl.disabled = true;
        saveBtn.disabled = true;
        currentPathEl.textContent = 'no file open';
      }
      loadDir(currentDir);
    }
  } catch (e) {
    alert('Delete failed.');
  }
});

saveBtn.addEventListener('click', async () => {
  if (!currentFile) return;
  saveStatusEl.textContent = 'saving…';
  const r = await fetch('/api/files/write?path=' + encodeURIComponent(currentFile), {
    method: 'POST',
    body: editorEl.value,
  });
  const data = await r.json();
  saveStatusEl.textContent = data.error ? ('error: ' + data.error) : 'saved ✓';
  if (!data.error) setTimeout(() => saveStatusEl.textContent = '', 2000);
});

// ---- upload ----
// Mirrors the server's BLOCKED_UPLOAD_EXTENSIONS list so a bad pick is
// rejected instantly client-side instead of round-tripping to the
// server first. The server enforces the same list regardless, so this
// is purely a faster no for an obviously-blocked file.
const BLOCKED_UPLOAD_EXTENSIONS = ['exe','dll','bat','cmd','com','msi','scr','zip','7z','rar','tar','gz','tgz'];
const uploadBtn = document.getElementById('upload-btn');
const uploadInput = document.getElementById('upload-input');
const uploadStatusEl = document.getElementById('upload-status');

uploadBtn.addEventListener('click', () => uploadInput.click());

uploadInput.addEventListener('change', async () => {
  const file = uploadInput.files[0];
  uploadInput.value = ''; // allow re-selecting the same file later
  if (!file) return;

  const ext = file.name.includes('.') ? file.name.split('.').pop().toLowerCase() : '';
  if (BLOCKED_UPLOAD_EXTENSIONS.includes(ext)) {
    uploadStatusEl.textContent = 'blocked file type: .' + ext;
    uploadStatusEl.className = 'error';
    return;
  }

  uploadStatusEl.textContent = 'uploading ' + file.name + '…';
  uploadStatusEl.className = '';
  try {
    const url = '/api/files/upload?path=' + encodeURIComponent(currentDir) + '&name=' + encodeURIComponent(file.name);
    const r = await fetch(url, { method: 'POST', body: file });
    const data = await r.json();
    if (data.error) {
      uploadStatusEl.textContent = data.error;
      uploadStatusEl.className = 'error';
    } else {
      uploadStatusEl.textContent = 'uploaded ✓';
      uploadStatusEl.className = 'ok';
      setTimeout(() => { uploadStatusEl.textContent = ''; uploadStatusEl.className = ''; }, 2000);
      loadDir(currentDir);
    }
  } catch (e) {
    uploadStatusEl.textContent = 'upload failed';
    uploadStatusEl.className = 'error';
  }
});

loadDir('');

// ---- plugins (Modrinth installer) ----

function escapeHtml(s) {
  const div = document.createElement('div');
  div.textContent = s;
  return div.innerHTML;
}

// Renders a settings form (used by both the generic Settings tab and
// the Backups tab's own settings sub-form) into `formEl` from a
// /api/.../settings-shaped `{fields: [...]}` response. Fields are
// tagged with `fieldsAttr` on their `data-key` host element so each
// form's save handler only collects its own inputs, even though both
// forms can be on the page (in different tabs) at once.
function renderSettingsForm(formEl, data, fieldsAttr) {
  if (data.error) { formEl.textContent = data.error; return; }
  formEl.textContent = '';
  let group = '';
  for (const f of data.fields) {
    if (f.group !== group) {
      group = f.group;
      const h = document.createElement('h3');
      h.textContent = group;
      formEl.append(h);
    }
    const label = document.createElement('label');
    const name = document.createElement('span');
    name.textContent = f.label;
    let input;
    if (f.kind === 'bool') {
      input = document.createElement('select');
      input.append(new Option('Not set', ''), new Option('On', 'true'), new Option('Off', 'false'));
    } else {
      input = document.createElement('input');
      if (f.kind === 'secret') {
        input.type = 'password';
        input.autocomplete = 'new-password';
        input.placeholder = f.set ? 'unchanged' : 'not set';
      }
    }
    input.value = f.value;
    input.dataset.key = f.key;
    input.dataset.was = input.value;
    input.dataset.form = fieldsAttr;
    label.append(name, input);
    formEl.append(label);
  }
}

async function loadSettings() {
  const data = await (await fetch('/api/settings')).json();
  renderSettingsForm(document.getElementById('settings-form'), data, 'main');
}

document.querySelector('[data-tab=settings]').addEventListener('click', () => {
  // Keep unsaved edits when switching tabs.
  const edited = [...document.querySelectorAll('[data-form=main]')].some(i => i.value !== i.dataset.was);
  if (!edited) loadSettings();
});

document.getElementById('settings-save').addEventListener('click', async () => {
  const note = document.getElementById('settings-note');
  const changes = [...document.querySelectorAll('[data-form=main]')]
    .filter(i => i.value !== i.dataset.was)
    .map(i => i.dataset.key + '=' + i.value);
  if (!changes.length) { note.textContent = 'Nothing changed.'; return; }
  const res = await fetch('/api/settings', { method: 'POST', body: changes.join('\n') });
  const data = await res.json();
  if (data.error) { note.textContent = data.error; return; }
  note.textContent = 'Saved. Restart mc-daemon to apply.';
  loadSettings();
});

// ---- Backups tab: Drive account linking + backup/Drive settings ----

async function loadBackupSettings() {
  const data = await (await fetch('/api/backups/settings')).json();
  renderSettingsForm(document.getElementById('backups-settings-form'), data, 'backups');
}

document.getElementById('backups-settings-save').addEventListener('click', async () => {
  const note = document.getElementById('backups-settings-note');
  const changes = [...document.querySelectorAll('[data-form=backups]')]
    .filter(i => i.value !== i.dataset.was)
    .map(i => i.dataset.key + '=' + i.value);
  if (!changes.length) { note.textContent = 'Nothing changed.'; return; }
  const res = await fetch('/api/backups/settings', { method: 'POST', body: changes.join('\n') });
  const data = await res.json();
  if (data.error) { note.textContent = data.error; return; }
  note.textContent = 'Saved. Restart mc-daemon to apply.';
  loadBackupSettings();
});

let linkPollTimer = null;

function stopLinkPolling() {
  if (linkPollTimer) { clearInterval(linkPollTimer); linkPollTimer = null; }
}

function showLinkBox(userCode, verificationUrl) {
  const box = document.getElementById('backups-link-box');
  box.style.display = '';
  box.innerHTML = '';
  const p1 = document.createElement('p');
  p1.textContent = 'Go to ' + verificationUrl + ' and enter this code:';
  const code = document.createElement('div');
  code.textContent = userCode;
  code.style.cssText = 'font-family:ui-monospace,monospace;font-size:20px;font-weight:600;letter-spacing:2px;margin:8px 0;';
  const p2 = document.createElement('p');
  p2.textContent = 'Waiting for you to approve it…';
  p2.id = 'backups-link-status';
  const cancel = document.createElement('button');
  cancel.textContent = 'Cancel';
  cancel.addEventListener('click', async () => {
    await fetch('/api/backups/link/cancel', { method: 'POST' });
    stopLinkPolling();
    box.style.display = 'none';
  });
  box.append(p1, code, p2, cancel);
}

function startLinkPolling() {
  stopLinkPolling();
  linkPollTimer = setInterval(async () => {
    const data = await (await fetch('/api/backups/link/poll')).json();
    const status = document.getElementById('backups-link-status');
    if (data.status === 'pending' || data.status === 'none') return;
    stopLinkPolling();
    if (data.status === 'linked') {
      document.getElementById('backups-link-box').style.display = 'none';
      loadBackupAccounts();
    } else if (status) {
      if (data.status === 'denied') status.textContent = 'Link was denied.';
      else if (data.status === 'expired') status.textContent = 'Code expired — click "Link a new account" to try again.';
      else status.textContent = 'Error: ' + (data.message || 'something went wrong.');
    }
  }, 3000);
}

async function loadBackupAccounts() {
  const el = document.getElementById('backups-accounts');
  const data = await (await fetch('/api/backups/accounts')).json();
  el.innerHTML = '';
  if (!data.accounts.length) {
    const p = document.createElement('p');
    p.textContent = 'No Google Drive accounts linked yet.';
    el.append(p);
  } else {
    for (const email of data.accounts) {
      const row = document.createElement('div');
      row.style.cssText = 'display:flex;align-items:center;gap:10px;padding:6px 0;';
      const name = document.createElement('span');
      name.textContent = email;
      name.style.flex = '1';
      const unlinkBtn = document.createElement('button');
      unlinkBtn.textContent = 'Unlink';
      unlinkBtn.addEventListener('click', async () => {
        if (!confirm('Unlink ' + email + '? Backups already on its Drive are left alone.')) return;
        const r = await fetch('/api/backups/unlink', { method: 'POST', body: email });
        const d = await r.json();
        if (d.error) alert(d.error); else loadBackupAccounts();
      });
      row.append(name, unlinkBtn);
      el.append(row);
    }
  }
  if (data.pending) {
    showLinkBox(data.pending.user_code, data.pending.verification_url);
    startLinkPolling();
  }
}

document.getElementById('backups-link-btn').addEventListener('click', async () => {
  const r = await fetch('/api/backups/link/start', { method: 'POST' });
  const data = await r.json();
  if (data.error) { alert(data.error); return; }
  showLinkBox(data.user_code, data.verification_url);
  startLinkPolling();
});

document.querySelector('[data-tab=backups]').addEventListener('click', () => {
  loadBackupAccounts();
  const edited = [...document.querySelectorAll('[data-form=backups]')].some(i => i.value !== i.dataset.was);
  if (!edited) loadBackupSettings();
});

</script>
<script src="/plugins.js"></script>
<script src="/jar.js"></script>
</body>
</html>"#.to_string()
}