//! Uploads finished backups to one or more Google Drive accounts,
//! authorized via OAuth's device-code flow (RFC 8628) — the right flow
//! for a headless daemon on a server with no browser of its own: it
//! prints a short code and a URL, the user punches both into a phone or
//! laptop, and this module polls until Google says yes.
//!
//! Multiple accounts can be linked at once (e.g. a personal Drive and a
//! backup-only service account's Drive); every backup is uploaded to
//! every linked account (see `upload_all`). Each account's tokens are
//! stored in their own file under a `.mc-daemon-drive/` folder, named by
//! the Google account's email address, which is fetched once right after
//! linking via the `userinfo` endpoint (the email itself is not secret —
//! it's only used as a stable, human-readable key for the token file and
//! for display in the admin panel / console).
//!
//! The link flow itself is driven step-by-step rather than as one
//! blocking call: `start_link()` kicks off a device-code request and
//! returns a `LinkHandle` with the code/URL to show the user, then the
//! caller polls `poll_link(&mut handle)` on its own schedule (e.g. once
//! every few seconds from a background thread) until it returns
//! `LinkPoll::Linked`, `::Denied`, `::Expired`, or `::Error`. This lets
//! the console and the admin panel both drive a link attempt without
//! blocking the whole daemon (or each other) the way the old
//! `link_account` did by sleeping in a loop on the main setup path.
//!
//! Same "no HTTP client crate" philosophy as modrinth.rs (see that
//! module's doc comment) — hand-rolled HTTP/1.1 over rustls, hand-rolled
//! JSON. The two modules don't share code: each talks to one external
//! API and is meant to be read on its own, so a little duplication of
//! the ~20-line TLS/HTTP core beats threading pub(crate) plumbing
//! through a module whose whole point was being a single-API exception.
//!
//! Scope used is `drive.file`, not full `drive` — Google only lets an app
//! with this scope see/touch files *it* created, so a leaked token can't
//! read anything else in the user's Drive. That also means the backups
//! folder this module creates is invisible to the Drive UI's regular
//! "shared with me" view; that's expected, not a bug — it shows up under
//! the app's own access only. If you want to browse it normally, create
//! a folder yourself in Drive and share it with the OAuth app, or just
//! trust the daemon's own listing (not implemented here, but the file
//! IDs are logged on upload). The userinfo lookup needs one extra scope,
//! `userinfo.email`, which only grants reading the linked account's own
//! email address — nothing else.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::modrinth::{parse_json, Json};

const OAUTH_HOST: &str = "oauth2.googleapis.com";
const DRIVE_HOST: &str = "www.googleapis.com";
const UPLOAD_HOST: &str = "www.googleapis.com";
const USERINFO_HOST: &str = "www.googleapis.com";
const SCOPE: &str = "https://www.googleapis.com/auth/drive.file https://www.googleapis.com/auth/userinfo.email";
const USER_AGENT: &str = "mc-daemon-backup/1.0";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Resumable-upload chunks are sent in multiples of this (Google's own
/// requirement, aside from the final chunk of a file).
const CHUNK_SIZE: usize = 8 * 1024 * 1024; // 8 MiB, multiple of 256 KiB

/// Folder (relative to the server's working_dir) holding one token file
/// per linked account, plus that account's cached backups-folder id.
/// Replaces the old single `.mc-daemon-drive-token` /
/// `.mc-daemon-drive-folder` files — those are no longer read or
/// written by this module (a pre-existing single-account install simply
/// shows zero linked accounts after upgrading, and must be relinked).
const ACCOUNTS_DIR: &str = ".mc-daemon-drive";

// Identifies the mc-daemon application itself to Google — it is not a
// per-user secret. OAuth "TV and Limited Input devices" clients are
// public clients: Google states plainly that apps of this type "cannot
// keep secrets confidential" (they ship inside distributed
// binaries/source same as this one does), which is exactly why Google
// still issues a client_secret for this app type even though it's meant
// to be embedded rather than protected. The actual per-user consent and
// access control happens later, in the device-code approval step and
// the refresh token that comes out of it — *that* token is the real
// secret, and it's the one thing this module keeps out of source (see
// ACCOUNTS_DIR above, written only to the server's own working_dir).
const CLIENT_ID: &str = "1000446006847-bggk42c56mb0nmvo4f9d2f8s42ed110u.apps.googleusercontent.com";
const CLIENT_SECRET: &str = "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";

#[derive(Clone)]
pub struct Settings {
    /// How many backups to keep *on Drive*, per linked account.
    /// Independent of the local `backup::Settings::keep` — you might
    /// want 5 local, 30 remote. Applied identically to every linked
    /// account (there is deliberately no per-account override).
    pub keep: usize,
    /// Delete the local backup directory once it's uploaded to Drive —
    /// but only once it has been uploaded successfully to *every*
    /// currently-linked account. A partial failure (one account's token
    /// expired, say) leaves the local copy in place even with this set,
    /// so nothing is lost; see `upload_all`'s doc comment.
    pub delete_local_after_upload: bool,
}

// ---------------------------------------------------------------------
// TLS/HTTP core (see module doc comment re: not sharing with modrinth.rs)
// ---------------------------------------------------------------------

fn root_store() -> Arc<rustls::RootCertStore> {
    static STORE: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            let mut store = rustls::RootCertStore::empty();
            store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            Arc::new(store)
        })
        .clone()
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(root_store())
                    .with_no_client_auth(),
            )
        })
        .clone()
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One HTTP/1.1 request over a fresh TCP+TLS connection. `body` is sent
/// as-is; Content-Length is always derived from `body.len()` here, so
/// callers should never add their own Content-Length to `headers` (that
/// would send the header twice). Content-Type, Accept, Authorization
/// etc. are the caller's responsibility. Unlike modrinth.rs's
/// `https_request`, this returns the status code and headers too
/// (needed to read `Location`, `Range`, and error JSON on non-2xx —
/// Drive's resumable upload protocol leans on all three).
fn request(
    host: &str,
    method: &str,
    path_and_query: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> io::Result<Response> {
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad host: {e}")))?;
    let mut conn = rustls::ClientConnection::new(tls_config(), server_name)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("tls setup failed: {e}")))?;

    let mut tcp = TcpStream::connect((host, 443))?;
    tcp.set_read_timeout(Some(IO_TIMEOUT))?;
    tcp.set_write_timeout(Some(IO_TIMEOUT))?;
    let _ = CONNECT_TIMEOUT; // documented intent, as in modrinth.rs

    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);

    let mut head = format!(
        "{method} {path_and_query} HTTP/1.1\r\n\
         Host: {host}\r\n\
         User-Agent: {USER_AGENT}\r\n\
         Connection: close\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");

    tls.write_all(head.as_bytes())?;
    if !body.is_empty() {
        tls.write_all(body)?;
    }

    read_http_response(&mut tls)
}

/// Reads one HTTP/1.1 response from `src`, stopping as soon as the
/// message is complete (per `Content-Length`, a chunked terminator, or
/// a `Connection: close` body that's only properly finished at EOF) —
/// rather than always reading until the socket closes.
///
/// This matters over TLS: a peer that closes the TCP connection without
/// sending a `close_notify` alert first makes rustls report an error
/// (`UnexpectedEof`, surfaced as "peer closed connection without
/// sending TLS close_notify") on the *next* read, even if every byte of
/// the response already arrived. That's correct, conservative behavior
/// on rustls's part — a `close_notify` is what distinguishes "the
/// server is done" from "a MITM truncated the response" — but plenty of
/// real servers (reverse proxies in particular; this has been observed
/// against Google's own endpoints) skip it when the HTTP framing
/// already said how much data to expect. So: once we can tell from the
/// framing that we have the whole message, a subsequent EOF-without-
/// close_notify is not an error — we already know nothing was
/// truncated. We only propagate that error if it happens *before* the
/// framing says we're done, since then a truncation is exactly what it
/// could mean.
fn read_http_response(src: &mut impl Read) -> io::Result<Response> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut header_end: Option<usize> = None;

    loop {
        // Have we read the headers yet? If so, see if we already have
        // the full body per the framing we now know.
        if header_end.is_none() {
            if let Some(pos) = find(&raw, b"\r\n\r\n") {
                header_end = Some(pos + 4);
            }
        }
        if let Some(end) = header_end {
            if let Some(need) = framed_total_len(&raw[..end], &raw[end..]) {
                if raw.len() >= need {
                    break;
                }
            }
        }

        match src.read(&mut chunk) {
            Ok(0) => break, // real EOF (with or without close_notify) — message ends here
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(e) if is_missing_close_notify(&e) => {
                // Peer dropped the connection without close_notify. If
                // framing already told us we have the whole message,
                // that's fine (see doc comment above). Otherwise this
                // genuinely might be a truncated response — propagate.
                if let Some(end) = header_end {
                    if framed_total_len(&raw[..end], &raw[end..]).is_none() {
                        // No Content-Length/chunked framing at all,
                        // i.e. the body was always meant to run to
                        // EOF — treat this the same as a normal close.
                        break;
                    }
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        }
    }

    parse_response(&raw)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Given the header block (including the trailing `\r\n\r\n`) and the
/// bytes of body collected so far, returns the total byte length the
/// full message (headers + body) will reach once fully received — or
/// `None` if the framing doesn't let us know in advance (no
/// `Content-Length` and not chunked, meaning the body is EOF-terminated
/// and we can't do better than "keep reading until closed").
fn framed_total_len(header_block: &[u8], body_so_far: &[u8]) -> Option<usize> {
    let header_text = String::from_utf8_lossy(header_block);
    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    for line in header_text.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().ok();
            }
        }
    }

    if chunked {
        // Complete once we see the terminating 0-length chunk (and its
        // trailing CRLF, with no trailers in any response this module
        // sends/receives).
        return find(body_so_far, b"\r\n0\r\n\r\n")
            .or_else(|| {
                // Body may start with the chunk directly (no leading
                // CRLF to match against), handle a leading "0\r\n\r\n".
                if body_so_far.starts_with(b"0\r\n\r\n") {
                    Some(0)
                } else {
                    None
                }
            })
            .map(|pos| header_block.len() + pos + b"\r\n0\r\n\r\n".len());
    }

    content_length.map(|len| header_block.len() + len)
}

/// True if `e` is rustls reporting that the peer closed the connection
/// without sending a TLS `close_notify` alert first.
fn is_missing_close_notify(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::UnexpectedEof
        && e.to_string().contains("close_notify")
}

fn parse_response(raw: &[u8]) -> io::Result<Response> {
    let separator = b"\r\n\r\n";
    let split_at = raw
        .windows(separator.len())
        .position(|w| w == separator)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let header_text = String::from_utf8_lossy(&raw[..split_at]).to_string();
    let mut body_bytes = raw[split_at + separator.len()..].to_vec();

    let mut lines = header_text.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut headers = Vec::new();
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_string();
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
                chunked = true;
            }
            headers.push((name, value));
        }
    }
    if chunked {
        body_bytes = dechunk(&body_bytes)?;
    }
    Ok(Response { status, headers, body: body_bytes })
}

fn dechunk(mut data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad chunk header"))?;
        let size_line = String::from_utf8_lossy(&data[..line_end]);
        let size_str = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunk body"));
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

/// Headers for a JSON request body. Doesn't set Content-Length —
/// `request()` already derives that from `body.len()` itself, so adding
/// it here too would send the header twice.
fn json_headers() -> Vec<(String, String)> {
    vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Accept".to_string(), "application/json".to_string()),
    ]
}

fn form_body(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Minimal JSON *string* builder — this module only ever sends small,
/// known-shape objects (metadata, token requests), so this is simpler
/// than hauling in a serializer. Matches plugins.rs's `quote`-style
/// approach to writing JSON by hand.
fn quote(s: &str) -> String {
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

/// Turns an email address into a safe file-name stem (Google emails are
/// already filesystem-safe apart from `@`/`.`, but this is defensive
/// against anything unexpected coming back from userinfo).
fn sanitize_file_stem(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '@' { c } else { '_' })
        .collect()
}

// ---------------------------------------------------------------------
// OAuth: device-code flow (non-blocking, step-by-step) + refresh
// ---------------------------------------------------------------------

struct Tokens {
    access_token: String,
    refresh_token: String,
    /// Unix seconds after which `access_token` should be treated as
    /// expired and refreshed before use.
    expires_at: u64,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn accounts_dir(working_dir: &Path) -> PathBuf {
    working_dir.join(ACCOUNTS_DIR)
}

fn token_path(working_dir: &Path, email: &str) -> PathBuf {
    accounts_dir(working_dir).join(format!("{}.token", sanitize_file_stem(email)))
}

fn folder_id_path(working_dir: &Path, email: &str) -> PathBuf {
    accounts_dir(working_dir).join(format!("{}.folder", sanitize_file_stem(email)))
}

fn save_tokens(working_dir: &Path, email: &str, tokens: &Tokens) -> io::Result<()> {
    // Not encrypted at rest — same trust model as web.rs/panel.rs storing
    // their passwords in the plain-text TOML config on this same
    // machine. Anyone who can read working_dir can already stop/replace
    // the server, so this isn't a new exposure.
    fs::create_dir_all(accounts_dir(working_dir))?;
    let text = format!(
        "refresh_token={}\naccess_token={}\nexpires_at={}\n",
        tokens.refresh_token, tokens.access_token, tokens.expires_at
    );
    fs::write(token_path(working_dir, email), text)
}

fn load_tokens(working_dir: &Path, email: &str) -> Option<Tokens> {
    let text = fs::read_to_string(token_path(working_dir, email)).ok()?;
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or("")
            .to_string()
    };
    let refresh_token = value("refresh_token");
    if refresh_token.is_empty() {
        return None;
    }
    Some(Tokens {
        access_token: value("access_token"),
        refresh_token,
        expires_at: value("expires_at").parse().unwrap_or(0),
    })
}

/// Every currently-linked account's email, sorted for stable display
/// order in the console/panel.
pub fn linked_accounts(working_dir: &Path) -> Vec<String> {
    let dir = accounts_dir(working_dir);
    let mut emails: Vec<String> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("token") {
                return None;
            }
            // The file stem is the sanitized email; since Google emails
            // only ever contain characters sanitize_file_stem leaves
            // untouched, the stem recovers the original email exactly.
            path.file_stem().and_then(|s| s.to_str()).map(String::from)
        })
        .filter(|email| load_tokens(working_dir, email).is_some())
        .collect();
    emails.sort();
    emails
}

pub fn is_linked(working_dir: &Path, email: &str) -> bool {
    load_tokens(working_dir, email).is_some()
}

/// Removes a linked account's saved tokens and cached folder id. Leaves
/// anything already uploaded to that account's Drive folder untouched —
/// this only forgets the daemon's own ability to reach it.
pub fn unlink(working_dir: &Path, email: &str) -> io::Result<()> {
    let token = token_path(working_dir, email);
    let folder = folder_id_path(working_dir, email);
    if token.exists() {
        fs::remove_file(&token)?;
    }
    let _ = fs::remove_file(&folder); // fine if there was never a cached folder id
    Ok(())
}

struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_url: String,
    interval: u64,
    expires_in: u64,
}

fn request_device_code() -> io::Result<DeviceCode> {
    let form = form_body(&[("client_id", CLIENT_ID), ("scope", SCOPE)]);
    let resp = request(
        OAUTH_HOST,
        "POST",
        "/device/code",
        &[("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string())],
        form.as_bytes(),
    )?;
    let json = parse_json_body(&resp)?;
    Ok(DeviceCode {
        device_code: field(&json, "device_code")?,
        user_code: field(&json, "user_code")?,
        verification_url: json
            .get("verification_url")
            .or_else(|| json.get("verification_uri"))
            .and_then(|v| v.as_str())
            .unwrap_or("https://www.google.com/device")
            .to_string(),
        interval: number_field(&json, "interval").unwrap_or(5),
        expires_in: number_field(&json, "expires_in").unwrap_or(1800),
    })
}

fn parse_json_body(resp: &Response) -> io::Result<Json> {
    let text = String::from_utf8_lossy(&resp.body).to_string();
    parse_json(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn field(json: &Json, key: &str) -> io::Result<String> {
    json.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("missing `{key}` in response")))
}

fn number_field(json: &Json, key: &str) -> Option<u64> {
    match json.get(key) {
        Some(Json::Number(n)) => Some(*n as u64),
        Some(Json::String(s)) => s.parse().ok(),
        _ => None,
    }
}

/// What the caller shows the user while a link attempt is in progress:
/// the short code to type and the URL to visit, plus enough state for
/// `poll_link` to keep stepping the flow forward.
pub struct LinkHandle {
    device_code: String,
    pub user_code: String,
    pub verification_url: String,
    interval: Duration,
    deadline: Instant,
    next_poll: Instant,
}

/// Starts a new device-code link attempt. Returns immediately (one HTTP
/// round-trip) with the code/URL to show the user; call `poll_link` on
/// the returned handle afterward — on whatever schedule suits the
/// caller (the console driver and the panel's background poller both do
/// this every few seconds) — until it resolves one way or another. This
/// never blocks waiting for the user to actually approve anything,
/// unlike the old `link_account`, so it's safe to call from a request
/// handler or a console-command dispatch without stalling the rest of
/// the daemon.
pub fn start_link() -> io::Result<LinkHandle> {
    let code = request_device_code()?;
    let now = Instant::now();
    Ok(LinkHandle {
        device_code: code.device_code,
        user_code: code.user_code,
        verification_url: code.verification_url,
        interval: Duration::from_secs(code.interval.max(5)),
        deadline: now + Duration::from_secs(code.expires_in),
        next_poll: now,
    })
}

pub enum LinkPoll {
    /// Not time to poll again yet, or Google says the user hasn't
    /// finished approving it. Keep calling `poll_link` later.
    Pending,
    /// The user approved it and the account's email was fetched. Tokens
    /// are already saved to disk — nothing further to do.
    Linked { email: String },
    /// The user explicitly declined the request on Google's side.
    Denied,
    /// The code expired before the user finished (`expires_in` ran out).
    Expired,
    /// Something else went wrong (network error, unexpected response).
    Error(String),
}

/// Advances a link attempt by one step. Safe to call often — it only
/// actually hits the network once `handle`'s own polling interval has
/// elapsed (Google's device-code flow requires waiting at least
/// `interval` seconds between polls, backing off further on
/// `slow_down`), returning `LinkPoll::Pending` the rest of the time.
pub fn poll_link(working_dir: &Path, handle: &mut LinkHandle) -> LinkPoll {
    let now = Instant::now();
    if now >= handle.deadline {
        return LinkPoll::Expired;
    }
    if now < handle.next_poll {
        return LinkPoll::Pending;
    }
    handle.next_poll = now + handle.interval;

    let form = form_body(&[
        ("client_id", CLIENT_ID),
        ("client_secret", CLIENT_SECRET),
        ("device_code", &handle.device_code),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
    ]);
    let resp = match request(
        OAUTH_HOST,
        "POST",
        "/token",
        &[("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string())],
        form.as_bytes(),
    ) {
        Ok(r) => r,
        // A single transient network error doesn't fail the whole
        // attempt — just try again at the next poll.
        Err(_) => return LinkPoll::Pending,
    };
    let json = match parse_json_body(&resp) {
        Ok(j) => j,
        Err(e) => return LinkPoll::Error(e.to_string()),
    };

    if resp.status == 200 {
        let access_token = match field(&json, "access_token") {
            Ok(t) => t,
            Err(e) => return LinkPoll::Error(e.to_string()),
        };
        let refresh_token = match field(&json, "refresh_token") {
            Ok(t) => t,
            Err(e) => return LinkPoll::Error(e.to_string()),
        };
        let expires_in = number_field(&json, "expires_in").unwrap_or(3600);

        let email = match fetch_email(&access_token) {
            Ok(e) => e,
            Err(e) => return LinkPoll::Error(format!("linked, but couldn't look up the account email: {e}")),
        };

        let tokens = Tokens { access_token, refresh_token, expires_at: now_secs() + expires_in };
        if let Err(e) = save_tokens(working_dir, &email, &tokens) {
            return LinkPoll::Error(format!("linked, but couldn't save the tokens: {e}"));
        }
        return LinkPoll::Linked { email };
    }

    let error = json.get("error").and_then(|v| v.as_str()).unwrap_or("");
    match error {
        "authorization_pending" => LinkPoll::Pending,
        "slow_down" => {
            handle.interval += Duration::from_secs(5);
            LinkPoll::Pending
        }
        "access_denied" => LinkPoll::Denied,
        "expired_token" => LinkPoll::Expired,
        other => LinkPoll::Error(if other.is_empty() { "unknown error".to_string() } else { other.to_string() }),
    }
}

fn now_secs() -> u64 {
    now()
}

/// The linked account's own email address, via Google's userinfo
/// endpoint — used purely as a stable, human-readable key for the token
/// file and for display; nothing else is read from this endpoint.
fn fetch_email(access_token: &str) -> io::Result<String> {
    let resp = request(
        USERINFO_HOST,
        "GET",
        "/oauth2/v2/userinfo",
        &with_auth(access_token, vec![]),
        &[],
    )?;
    let json = parse_json_body(&resp)?;
    if resp.status != 200 {
        return Err(drive_error(resp.status, &json, "couldn't look up the account's email"));
    }
    field(&json, "email")
}

/// Returns a currently-valid access token for `email`, refreshing the
/// saved one if it's expired (or about to be — 60s of slack for request
/// latency).
fn access_token(working_dir: &Path, email: &str) -> io::Result<String> {
    let mut tokens = load_tokens(working_dir, email).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{email} isn't linked (or was unlinked) — link it again from the console or panel"),
        )
    })?;

    if now() + 60 < tokens.expires_at && !tokens.access_token.is_empty() {
        return Ok(tokens.access_token);
    }

    let form = form_body(&[
        ("client_id", CLIENT_ID),
        ("client_secret", CLIENT_SECRET),
        ("refresh_token", &tokens.refresh_token),
        ("grant_type", "refresh_token"),
    ]);
    let resp = request(
        OAUTH_HOST,
        "POST",
        "/token",
        &[("Content-Type".to_string(), "application/x-www-form-urlencoded".to_string())],
        form.as_bytes(),
    )?;
    let json = parse_json_body(&resp)?;
    if resp.status != 200 {
        let error = json.get("error").and_then(|v| v.as_str()).unwrap_or("refresh failed");
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("couldn't refresh Google Drive access for {email} ({error}) — you may need to link it again"),
        ));
    }
    let access_token = field(&json, "access_token")?;
    let expires_in = number_field(&json, "expires_in").unwrap_or(3600);
    tokens.access_token = access_token.clone();
    tokens.expires_at = now() + expires_in;
    save_tokens(working_dir, email, &tokens)?;
    Ok(access_token)
}

// ---------------------------------------------------------------------
// Drive: folder + resumable upload + retention
// ---------------------------------------------------------------------

/// Finds (and caches) the ID of the "mc-daemon backups" folder this app
/// owns in `email`'s Drive, creating it on first use. Cached in a file
/// rather than looked up by name every time — `drive.file` scope means
/// only this app's own folder is visible anyway, so there's no
/// ambiguity to re-resolve.
fn backups_folder_id(working_dir: &Path, email: &str, token: &str) -> io::Result<String> {
    let cache = folder_id_path(working_dir, email);
    if let Ok(id) = fs::read_to_string(&cache) {
        let id = id.trim();
        if !id.is_empty() {
            return Ok(id.to_string());
        }
    }

    let metadata = format!(
        "{{\"name\":{},\"mimeType\":\"application/vnd.google-apps.folder\"}}",
        quote("mc-daemon backups")
    );
    let resp = request(
        DRIVE_HOST,
        "POST",
        "/drive/v3/files?fields=id",
        &with_auth(token, json_headers()),
        metadata.as_bytes(),
    )?;
    let json = parse_json_body(&resp)?;
    if resp.status != 200 {
        return Err(drive_error(resp.status, &json, "couldn't create the Drive backups folder"));
    }
    let id = field(&json, "id")?;
    fs::create_dir_all(accounts_dir(working_dir))?;
    fs::write(&cache, &id)?;
    Ok(id)
}

fn with_auth(token: &str, mut headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    headers
}

fn drive_error(status: u16, json: &Json, context: &str) -> io::Error {
    let detail = json
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(|m| m.as_str())
        .unwrap_or("no further detail");
    io::Error::new(io::ErrorKind::Other, format!("{context}: HTTP {status} ({detail})"))
}

/// Uploads a single file's bytes to Drive via the resumable-upload
/// protocol: one POST to start a session (gets a per-upload URL back in
/// `Location`), then PUT chunks with `Content-Range`, retrying a chunk
/// on transient failure rather than restarting the whole upload — the
/// whole point of "resumable" for something that can be gigabytes over
/// a home connection.
fn upload_resumable(token: &str, folder_id: &str, name: &str, reader: &mut impl Read, total_len: u64) -> io::Result<String> {
    let metadata = format!("{{\"name\":{},\"parents\":[{}]}}", quote(name), quote(folder_id));
    let start = request(
        UPLOAD_HOST,
        "POST",
        "/upload/drive/v3/files?uploadType=resumable&fields=id",
        &with_auth(token, json_headers()),
        metadata.as_bytes(),
    )?;
    if start.status != 200 {
        let json = parse_json_body(&start)?;
        return Err(drive_error(start.status, &json, "couldn't start the upload"));
    }
    let session_url = start
        .header("Location")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no upload session URL returned"))?
        .to_string();
    let (session_host, session_path) = split_url(&session_url)?;

    let mut sent: u64 = 0;
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        let mut filled = 0;
        while filled < buf.len() {
            let n = reader.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 && sent < total_len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "source ended before expected length"));
        }
        let chunk = &buf[..filled];
        let range_end = sent + chunk.len() as u64;
        let is_last = range_end >= total_len;

        let resp = upload_chunk_with_retry(&session_host, &session_path, chunk, sent, total_len)?;
        sent = range_end;

        if is_last {
            if resp.status == 200 || resp.status == 201 {
                let json = parse_json_body(&resp)?;
                return field(&json, "id");
            }
            let json = parse_json_body(&resp)?;
            return Err(drive_error(resp.status, &json, "upload finished but Drive rejected it"));
        }
        // 308 = "keep going" for a resumable upload; anything else on a
        // non-final chunk is unexpected.
        if resp.status != 308 {
            let json = parse_json_body(&resp)?;
            return Err(drive_error(resp.status, &json, "upload interrupted"));
        }
    }
}

/// One chunk, retried a few times on transient (5xx / connection) errors
/// by first asking Drive how much it actually has (via a zero-length
/// probe request) and resuming from there — this is what makes the
/// upload survive a dropped connection instead of starting over.
fn upload_chunk_with_retry(
    host: &str,
    path: &str,
    chunk: &[u8],
    offset: u64,
    total_len: u64,
) -> io::Result<Response> {
    const MAX_ATTEMPTS: u32 = 5;
    let mut attempt = 0;
    let mut data = chunk;
    let mut start = offset;

    loop {
        attempt += 1;
        let end = start + data.len() as u64;
        let total_str = if total_len > 0 { total_len.to_string() } else { "*".to_string() };
        let range = format!("bytes {start}-{}/{total_str}", end.saturating_sub(1).max(start));
        // Content-Length isn't set here — request() derives it from
        // `data.len()` itself (see its doc comment).
        let headers = vec![(
            "Content-Range".to_string(),
            if data.is_empty() { format!("bytes */{total_str}") } else { range },
        )];
        match request(host, "PUT", path, &headers, data) {
            Ok(resp) if resp.status < 500 => return Ok(resp),
            Ok(_) | Err(_) if attempt >= MAX_ATTEMPTS => {
                return Err(io::Error::new(io::ErrorKind::Other, "upload chunk failed after retries"))
            }
            _ => {
                // Ask Drive what it actually has, resume from there.
                thread_sleep(Duration::from_secs(2u64.pow(attempt.min(4))));
                let probe = request(
                    host,
                    "PUT",
                    path,
                    &[("Content-Range".to_string(), format!("bytes */{total_str}"))],
                    &[],
                );
                if let Ok(probe) = probe {
                    if let Some(range) = probe.header("Range") {
                        if let Some(upper) = range.rsplit('-').next().and_then(|n| n.parse::<u64>().ok()) {
                            let have = upper + 1;
                            if have > start {
                                let skip = (have - start) as usize;
                                if skip <= chunk.len() {
                                    data = &chunk[skip..];
                                    start = have;
                                    continue;
                                }
                            }
                        }
                    }
                }
                // Couldn't determine progress — retry the same range.
            }
        }
    }
}

fn thread_sleep(d: Duration) {
    std::thread::sleep(d);
}

fn split_url(url: &str) -> io::Result<(String, String)> {
    let rest = url.strip_prefix("https://").ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "upload session URL wasn't https")
    })?;
    match rest.split_once('/') {
        Some((host, path)) => Ok((host.to_string(), format!("/{path}"))),
        None => Ok((rest.to_string(), "/".to_string())),
    }
}

/// Lists this app's backup files in `email`'s backups folder, oldest
/// first (by Drive creation time), for retention pruning.
fn list_backups(token: &str, folder_id: &str) -> io::Result<Vec<(String, String)>> {
    let query = format!("'{folder_id}' in parents and trashed=false");
    let path = format!(
        "/drive/v3/files?q={}&fields=files(id,name)&orderBy=createdTime&pageSize=1000",
        percent_encode(&query)
    );
    let resp = request(DRIVE_HOST, "GET", &path, &with_auth(token, vec![]), &[])?;
    let json = parse_json_body(&resp)?;
    if resp.status != 200 {
        return Err(drive_error(resp.status, &json, "couldn't list Drive backups"));
    }
    let files = json.get("files").and_then(|f| f.as_array()).unwrap_or(&[]);
    Ok(files
        .iter()
        .filter_map(|f| {
            let id = f.get("id")?.as_str()?.to_string();
            let name = f.get("name")?.as_str()?.to_string();
            Some((id, name))
        })
        .collect())
}

fn delete_file(token: &str, file_id: &str) -> io::Result<()> {
    let path = format!("/drive/v3/files/{file_id}");
    let resp = request(DRIVE_HOST, "DELETE", &path, &with_auth(token, vec![]), &[])?;
    if resp.status != 204 && resp.status != 200 {
        let json = parse_json_body(&resp)?;
        return Err(drive_error(resp.status, &json, "couldn't delete an old Drive backup"));
    }
    Ok(())
}

/// Zips `backup_dir` and uploads it to `email`'s Drive backups folder,
/// then prunes that account's old Drive backups down to `settings.keep`.
/// Takes the already-zipped file so `upload_all` only has to zip once
/// for however many accounts are linked.
fn upload_one(working_dir: &Path, email: &str, zip_path: &Path, name: &str, settings: &Settings) -> io::Result<()> {
    let token = access_token(working_dir, email)?;
    let folder_id = backups_folder_id(working_dir, email, &token)?;

    let mut file = File::open(zip_path)?;
    let total_len = file.metadata()?.len();
    println!(
        "[mc-daemon] uploading {name}.zip to Google Drive ({email}) ({} MB)...",
        total_len / 1_048_576
    );
    let file_id = upload_resumable(&token, &folder_id, &format!("{name}.zip"), &mut file, total_len)?;
    println!("[mc-daemon] upload to {email} finished (Drive file id: {file_id}).");

    if settings.keep > 0 {
        let mut existing = list_backups(&token, &folder_id)?;
        existing.retain(|(id, _)| id != &file_id);
        // `existing` is oldest-first already (orderBy=createdTime);
        // the file we just uploaded isn't in it, so prune down to
        // keep - 1 of the rest.
        let keep_existing = settings.keep.saturating_sub(1);
        for (id, old_name) in existing.iter().take(existing.len().saturating_sub(keep_existing)) {
            if let Err(e) = delete_file(&token, id) {
                eprintln!("[mc-daemon] couldn't delete old Drive backup {old_name} on {email}: {e}");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Public entry point: called from a background thread backup::run()
// spawns after a local backup, once save-on has already gone out —
// never awaited inline, since an upload can run far longer than the
// local copy and nothing about run()'s return should wait on it.
// ---------------------------------------------------------------------

/// Zips `backup_dir` (store-only, no compression — see zip.rs) and
/// uploads it to every currently-linked Drive account in turn, pruning
/// each account's old backups down to `settings.keep` as it goes. A
/// failure uploading to one account is logged and does not stop the
/// others — the local backup this is called on is already safe on disk
/// regardless of how Drive goes, matching the non-fatal contract
/// `backup::run` relies on (by the time this runs, `run()` may already
/// have returned to its caller). The local copy is removed afterward
/// (when `settings.delete_local_after_upload` is set) only if *every*
/// linked account succeeded; otherwise it's kept, since deleting it
/// would mean the backup only partially made it off this machine.
///
/// Returns `Ok(())` if there were no linked accounts at all (nothing to
/// do) or if every upload succeeded; returns the first error encountered
/// only to signal "at least one account failed" — since this now runs on
/// its own thread after `run()` has already returned, that return value
/// has no caller left to report to and exists only for logging/tests.
pub fn upload_all(working_dir: &Path, backup_dir: &Path, settings: &Settings) -> io::Result<()> {
    let accounts = linked_accounts(working_dir);
    if accounts.is_empty() {
        return Ok(());
    }

    let name = backup_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad backup directory name"))?;
    let zip_path = working_dir.join(format!(".{name}.zip.tmp"));
    crate::zip::write_dir(backup_dir, &zip_path)?;
    let cleanup_zip = || {
        let _ = fs::remove_file(&zip_path);
    };

    let mut first_error: Option<io::Error> = None;
    let mut all_ok = true;
    for email in &accounts {
        if let Err(e) = upload_one(working_dir, email, &zip_path, name, settings) {
            eprintln!("[mc-daemon] backup made locally, but Google Drive upload to {email} failed: {e}");
            all_ok = false;
            if first_error.is_none() {
                first_error = Some(e);
            }
        }
    }

    cleanup_zip();

    if all_ok && settings.delete_local_after_upload {
        if let Err(e) = fs::remove_dir_all(backup_dir) {
            eprintln!("[mc-daemon] uploaded to Drive but couldn't remove local copy {}: {e}", backup_dir.display());
        }
    }

    match first_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}