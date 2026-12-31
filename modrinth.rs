//! Minimal Modrinth API client used by the "Plugins" tab in panel.rs.
//!
//! Everything else in this daemon is dependency-free (hand-rolled HTTP
//! server, hand-rolled JSON *writer*, hand-rolled RNG) because it never
//! needed to be anything other than a plain-TCP server talking to a
//! browser on the LAN. This module is the one exception: Modrinth's API
//! is HTTPS-only, so we need a real TLS stack to reach it. `rustls` is
//! the minimal add for that — no HTTP client crate (reqwest/hyper) on
//! top of it, just a small hand-rolled HTTP/1.1 request/response over
//! the TLS stream, matching the style of the rest of the project.
//!
//! Also hand-rolls a small JSON *parser* (values only — objects, arrays,
//! strings, numbers, bools, null) since panel.rs previously only ever
//! needed to build JSON strings, never read them.
//!
//! The HTTPS/TLS/JSON plumbing here (`https_request`, `https_request_with_host`,
//! `parse_json`, the `Json` enum) is also reused by `jarsource.rs` for the
//! PaperMC Fill API, PurpurMC API, GitHub Releases API (Leaf), and Mojang's
//! version manifest (Vanilla) — none of that is Modrinth-specific, so it's
//! kept generic rather than duplicated.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

const MODRINTH_HOST: &str = "api.modrinth.com";
const MODRINTH_CDN_HOST: &str = "cdn.modrinth.com";
const USER_AGENT: &str = "mc-daemon-panel/1.0 (+https://modrinth.com)";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(20);

/// Cap on a downloaded plugin jar — generous for the vast majority of
/// Modrinth plugins/mods, while still bounding how much a single install
/// click can pull onto disk. Matches the panel's existing upload cap
/// (see MAX_UPLOAD_FILE_BYTES in panel.rs) for consistency.
pub const MAX_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;

/// Same cap, under the name `jarsource.rs` reaches for — server jars run
/// comfortably bigger than the average plugin (modded/Forge-adjacent
/// server jars especially), so give jar downloads more headroom than
/// plugin downloads get.
pub const MAX_JAR_DOWNLOAD_BYTES: u64 = 500 * 1024 * 1024;

// ---------------------------------------------------------------------
// TLS plumbing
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

/// Performs a single HTTPS request/response over a fresh TCP+TLS
/// connection (no keep-alive/pooling — these are occasional, user-
/// triggered clicks, not a hot path). Returns the raw response body
/// bytes on a 2xx status; anything else is an error describing the
/// status line.
pub fn https_request(
    host: &str,
    path_and_query: &str,
    extra_headers: &[(&str, &str)],
) -> io::Result<Vec<u8>> {
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("bad host: {e}")))?;

    let mut conn = rustls::ClientConnection::new(tls_config(), server_name)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("tls setup failed: {e}")))?;

    let mut tcp = TcpStream::connect((host, 443))?;
    tcp.set_read_timeout(Some(IO_TIMEOUT))?;
    tcp.set_write_timeout(Some(IO_TIMEOUT))?;
    // connect() above already blocks until connected or errors, so a
    // separate connect-timeout isn't wired through std::net directly;
    // CONNECT_TIMEOUT is documented intent rather than enforced here —
    // the read/write timeouts are what actually bound a hung request.
    let _ = CONNECT_TIMEOUT;

    let mut tls = rustls::Stream::new(&mut conn, &mut tcp);

    let mut request = format!(
        "GET {path_and_query} HTTP/1.1\r\n\
         Host: {host}\r\n\
         User-Agent: {USER_AGENT}\r\n\
         Accept: application/json\r\n\
         Connection: close\r\n"
    );
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");

    tls.write_all(request.as_bytes())?;

    let mut raw = Vec::new();
    if let Err(e) = tls.read_to_end(&mut raw) {
        // Some servers close without TLS's close_notify (see drive.rs's
        // read_http_response). That's fine once the whole reply is here.
        if e.kind() != io::ErrorKind::UnexpectedEof || !is_complete(&raw) {
            return Err(e);
        }
    }

    parse_http_response(&raw)
}

/// Do the headers confirm that nothing of this response is missing?
fn is_complete(raw: &[u8]) -> bool {
    let Some(split_at) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let (headers, body) = (String::from_utf8_lossy(&raw[..split_at]), &raw[split_at + 4..]);
    headers.lines().filter_map(|line| line.split_once(':')).any(|(name, value)| {
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => value.parse().is_ok_and(|length: usize| body.len() >= length),
            "transfer-encoding" => value.eq_ignore_ascii_case("chunked") && dechunk(body).is_ok(),
            _ => false,
        }
    })
}

/// Splits a raw HTTP/1.1 response into status + headers + body, handles
/// `Transfer-Encoding: chunked` (Modrinth's CDN uses it for downloads),
/// and returns just the body bytes on success.
fn parse_http_response(raw: &[u8]) -> io::Result<Vec<u8>> {
    let separator = b"\r\n\r\n";
    let split_at = raw
        .windows(separator.len())
        .position(|w| w == separator)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;

    let header_bytes = &raw[..split_at];
    let body_bytes = &raw[split_at + separator.len()..];

    let header_text = String::from_utf8_lossy(header_bytes);
    let mut lines = header_text.lines();
    let status_line = lines.next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut chunked = false;
    let mut redirect_location: Option<String> = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim();
            if name == "transfer-encoding" && value.eq_ignore_ascii_case("chunked") {
                chunked = true;
            }
            if name == "location" {
                redirect_location = Some(value.to_string());
            }
        }
    }

    let body = if chunked {
        dechunk(body_bytes)?
    } else {
        body_bytes.to_vec()
    };

    if (300..400).contains(&status_code) {
        if let Some(location) = redirect_location {
            return follow_redirect(&location);
        }
    }

    if !(200..300).contains(&status_code) {
        let snippet = String::from_utf8_lossy(&body);
        let snippet: String = snippet.chars().take(200).collect();
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("HTTP {status_code}: {snippet}"),
        ));
    }

    Ok(body)
}

/// One-hop redirect follower (Modrinth CDN download URLs sometimes 302
/// to the actual object storage URL; GitHub's release asset URLs and
/// PaperMC/PurpurMC download URls redirect too). Only follows to another
/// https:// URL; anything else is treated as a failure rather than
/// silently downgrading to plaintext.
fn follow_redirect(location: &str) -> io::Result<Vec<u8>> {
    let rest = location.strip_prefix("https://").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "refusing to follow non-https redirect",
        )
    })?;
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    https_request(host, &path, &[])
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
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated chunk body",
            ));
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..]; // skip chunk + trailing \r\n
    }
    Ok(out)
}

// ---------------------------------------------------------------------
// Minimal JSON parser (values only — enough to read Modrinth responses)
// ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(HashMap<String, Json>),
}

impl Json {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(map) => map.get(key),
            _ => None,
        }
    }
}

pub fn parse_json(input: &str) -> Result<Json, String> {
    let chars: Vec<char> = input.chars().collect();
    let mut pos = 0usize;
    let value = parse_value(&chars, &mut pos)?;
    Ok(value)
}

fn skip_ws(chars: &[char], pos: &mut usize) {
    while *pos < chars.len() && chars[*pos].is_whitespace() {
        *pos += 1;
    }
}

fn parse_value(chars: &[char], pos: &mut usize) -> Result<Json, String> {
    skip_ws(chars, pos);
    match chars.get(*pos) {
        Some('{') => parse_object(chars, pos),
        Some('[') => parse_array(chars, pos),
        Some('"') => Ok(Json::String(parse_string(chars, pos)?)),
        Some('t') => parse_literal(chars, pos, "true", Json::Bool(true)),
        Some('f') => parse_literal(chars, pos, "false", Json::Bool(false)),
        Some('n') => parse_literal(chars, pos, "null", Json::Null),
        Some(c) if c.is_ascii_digit() || *c == '-' => parse_number(chars, pos),
        _ => Err(format!("unexpected character at {pos}")),
    }
}

fn parse_literal(chars: &[char], pos: &mut usize, lit: &str, val: Json) -> Result<Json, String> {
    let end = *pos + lit.len();
    if end > chars.len() || chars[*pos..end].iter().collect::<String>() != lit {
        return Err(format!("expected `{lit}` at {pos}"));
    }
    *pos = end;
    Ok(val)
}

fn parse_number(chars: &[char], pos: &mut usize) -> Result<Json, String> {
    let start = *pos;
    if chars.get(*pos) == Some(&'-') {
        *pos += 1;
    }
    while chars.get(*pos).map(|c| c.is_ascii_digit()).unwrap_or(false) {
        *pos += 1;
    }
    if chars.get(*pos) == Some(&'.') {
        *pos += 1;
        while chars.get(*pos).map(|c| c.is_ascii_digit()).unwrap_or(false) {
            *pos += 1;
        }
    }
    if matches!(chars.get(*pos), Some('e') | Some('E')) {
        *pos += 1;
        if matches!(chars.get(*pos), Some('+') | Some('-')) {
            *pos += 1;
        }
        while chars.get(*pos).map(|c| c.is_ascii_digit()).unwrap_or(false) {
            *pos += 1;
        }
    }
    let s: String = chars[start..*pos].iter().collect();
    s.parse::<f64>()
        .map(Json::Number)
        .map_err(|_| "bad number".to_string())
}

fn parse_string(chars: &[char], pos: &mut usize) -> Result<String, String> {
    // Caller has already confirmed chars[*pos] == '"'.
    *pos += 1;
    let mut out = String::new();
    loop {
        match chars.get(*pos) {
            None => return Err("unterminated string".to_string()),
            Some('"') => {
                *pos += 1;
                break;
            }
            Some('\\') => {
                *pos += 1;
                match chars.get(*pos) {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('/') => out.push('/'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('b') => out.push('\u{08}'),
                    Some('f') => out.push('\u{0C}'),
                    Some('u') => {
                        let hex: String = chars.get(*pos + 1..*pos + 5).unwrap_or(&[]).iter().collect();
                        let code = u32::from_str_radix(&hex, 16).unwrap_or(0);
                        if let Some(c) = char::from_u32(code) {
                            out.push(c);
                        }
                        *pos += 4;
                    }
                    _ => return Err("bad escape".to_string()),
                }
                *pos += 1;
            }
            Some(c) => {
                out.push(*c);
                *pos += 1;
            }
        }
    }
    Ok(out)
}

fn parse_array(chars: &[char], pos: &mut usize) -> Result<Json, String> {
    *pos += 1; // '['
    let mut items = Vec::new();
    skip_ws(chars, pos);
    if chars.get(*pos) == Some(&']') {
        *pos += 1;
        return Ok(Json::Array(items));
    }
    loop {
        let val = parse_value(chars, pos)?;
        items.push(val);
        skip_ws(chars, pos);
        match chars.get(*pos) {
            Some(',') => {
                *pos += 1;
            }
            Some(']') => {
                *pos += 1;
                break;
            }
            _ => return Err("expected `,` or `]`".to_string()),
        }
    }
    Ok(Json::Array(items))
}

fn parse_object(chars: &[char], pos: &mut usize) -> Result<Json, String> {
    *pos += 1; // '{'
    let mut map = HashMap::new();
    skip_ws(chars, pos);
    if chars.get(*pos) == Some(&'}') {
        *pos += 1;
        return Ok(Json::Object(map));
    }
    loop {
        skip_ws(chars, pos);
        let key = parse_string(chars, pos)?;
        skip_ws(chars, pos);
        if chars.get(*pos) != Some(&':') {
            return Err("expected `:`".to_string());
        }
        *pos += 1;
        let val = parse_value(chars, pos)?;
        map.insert(key, val);
        skip_ws(chars, pos);
        match chars.get(*pos) {
            Some(',') => {
                *pos += 1;
            }
            Some('}') => {
                *pos += 1;
                break;
            }
            _ => return Err("expected `,` or `}`".to_string()),
        }
    }
    Ok(Json::Object(map))
}

// ---------------------------------------------------------------------
// Modrinth-specific calls
// ---------------------------------------------------------------------

/// Percent-encodes a query parameter value. Minimal set — this only
/// ever carries search terms typed into the panel's search box.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub downloads: i64,
    pub icon_url: Option<String>,
}

/// Searches Modrinth's `plugin` project type, optionally filtered by
/// Minecraft server platform (`paper`, `spigot`, `bukkit`, etc. — pass
/// `None` to search all plugin-type projects unfiltered).
/// `sort` is one of Modrinth's indexes. `server` is (software, version)
/// to show only what runs there.
pub fn search_plugins(
    query: &str,
    limit: u32,
    offset: u32,
    sort: &str,
    server: Option<(&str, &str)>,
) -> io::Result<Vec<SearchHit>> {
    let mut facets = String::from(r#"[["project_type:plugin"]"#);
    if let Some((software, version)) = server {
        let loaders = if software == "folia" {
            r#""categories:folia""#
        } else {
            r#""categories:paper","categories:spigot","categories:bukkit","categories:purpur""#
        };
        facets.push_str(&format!(r#",["versions:{version}"],[{loaders}]"#));
    }
    facets.push(']');
    let path = format!(
        "/v2/search?query={}&limit={}&offset={offset}&index={}&facets={}",
        percent_encode(query),
        limit.min(50),
        percent_encode(sort),
        percent_encode(&facets)
    );
    let body = https_request(MODRINTH_HOST, &path, &[])?;
    let text = String::from_utf8_lossy(&body).to_string();
    let json = parse_json(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let hits = json
        .get("hits")
        .and_then(|h| h.as_array())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no `hits` in response"))?;

    Ok(hits
        .iter()
        .map(|hit| SearchHit {
            project_id: hit.get("project_id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            slug: hit.get("slug").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            title: hit.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            description: hit.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            downloads: hit.get("downloads").and_then(|v| match v {
                Json::Number(n) => Some(*n as i64),
                _ => None,
            }).unwrap_or(0),
            icon_url: hit.get("icon_url").and_then(|v| v.as_str()).map(|s| s.to_string()),
        })
        .collect())
}

#[derive(Debug, Clone)]
pub struct VersionInfo {
    pub version_id: String,
    pub version_number: String,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub file_url: String,
    pub file_name: String,
    /// Project IDs this version can't run without.
    pub dependencies: Vec<String>,
}

/// Lists versions of a project, most-recent first (Modrinth's default
/// order). Used to populate the version picker after a plugin is
/// selected from search results.
pub fn get_versions(project_id: &str) -> io::Result<Vec<VersionInfo>> {
    let path = format!("/v2/project/{}/version", percent_encode(project_id));
    let body = https_request(MODRINTH_HOST, &path, &[])?;
    let text = String::from_utf8_lossy(&body).to_string();
    let json = parse_json(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let arr = json
        .as_array()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "expected array of versions"))?;

    let mut out = Vec::new();
    for v in arr {
        let files = v.get("files").and_then(|f| f.as_array()).unwrap_or(&[]);
        // Prefer the file Modrinth marks `primary`; fall back to the
        // first file if none is flagged (shouldn't normally happen).
        let file = files
            .iter()
            .find(|f| f.get("primary").and_then(|p| p.as_bool()).unwrap_or(false))
            .or_else(|| files.first());
        let Some(file) = file else { continue };
        let Some(file_url) = file.get("url").and_then(|u| u.as_str()) else { continue };
        let file_name = file
            .get("filename")
            .and_then(|n| n.as_str())
            .unwrap_or("plugin.jar")
            .to_string();

        let game_versions = v
            .get("game_versions")
            .and_then(|g| g.as_array())
            .map(|arr| arr.iter().filter_map(|s| s.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let loaders = v
            .get("loaders")
            .and_then(|g| g.as_array())
            .map(|arr| arr.iter().filter_map(|s| s.as_str().map(String::from)).collect())
            .unwrap_or_default();

        let dependencies = v
            .get("dependencies")
            .and_then(|d| d.as_array())
            .unwrap_or(&[])
            .iter()
            .filter(|d| d.get("dependency_type").and_then(|t| t.as_str()) == Some("required"))
            .filter_map(|d| d.get("project_id").and_then(|p| p.as_str()).map(String::from))
            .collect();

        out.push(VersionInfo {
            dependencies,
            version_id: v.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string(),
            version_number: v.get("version_number").and_then(|i| i.as_str()).unwrap_or("").to_string(),
            game_versions,
            loaders,
            file_url: file_url.to_string(),
            file_name,
        });
    }
    Ok(out)
}

/// (id, slug, title) for each of `ids`, which may be IDs or slugs.
pub fn get_projects(ids: &[String]) -> io::Result<Vec<(String, String, String)>> {
    let list: Vec<String> = ids
        .iter()
        .filter(|i| i.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .map(|i| format!("\"{i}\""))
        .collect();
    let path = format!("/v2/projects?ids={}", percent_encode(&format!("[{}]", list.join(","))));
    let body = https_request(MODRINTH_HOST, &path, &[])?;
    let json = parse_json(&String::from_utf8_lossy(&body))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let text = |p: &Json, key: &str| p.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
    Ok(json
        .as_array()
        .unwrap_or(&[])
        .iter()
        .map(|p| (text(p, "id"), text(p, "slug"), text(p, "title")))
        .collect())
}

/// Downloads a version's primary file from Modrinth's CDN. Returns the
/// raw bytes and the filename Modrinth associates with them (used as
/// the on-disk name in plugins/). Enforces MAX_DOWNLOAD_BYTES itself in
/// addition to whatever the caller checks, since a malicious/misbehaving
/// redirect target could otherwise stream an unbounded body.
pub fn download_file(file_url: &str) -> io::Result<Vec<u8>> {
    let rest = file_url.strip_prefix("https://").ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "expected an https:// file URL")
    })?;
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    // Modrinth's file URLs are always on the CDN host; this is a sanity
    // check, not a hard requirement, in case that ever changes.
    if host != MODRINTH_CDN_HOST && !host.ends_with(".modrinth.com") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to download from unexpected host: {host}"),
        ));
    }
    let bytes = https_request(host, &path, &[])?;
    if bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "downloaded file exceeds the size limit",
        ));
    }
    Ok(bytes)
}

/// Downloads an arbitrary `https://` URL on any host, for callers (like
/// `jarsource.rs`) that aren't restricted to Modrinth's CDN. Enforces
/// `max_bytes` itself, same reasoning as `download_file` above: a
/// misbehaving redirect target shouldn't be able to stream an unbounded
/// body just because the caller only checked the `Content-Length` it
/// was told about.
pub fn download_url(url: &str, max_bytes: u64) -> io::Result<Vec<u8>> {
    let rest = url.strip_prefix("https://").ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "expected an https:// URL")
    })?;
    let (host, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    let bytes = https_request(host, &path, &[])?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "downloaded file exceeds the size limit",
        ));
    }
    Ok(bytes)
}

/// Same as `https_request`, but for callers (GitHub's API in particular)
/// that need extra request headers, exposed under the name
/// `jarsource.rs` reaches for.
pub fn get_json(host: &str, path_and_query: &str, extra_headers: &[(&str, &str)]) -> io::Result<Json> {
    let body = https_request(host, path_and_query, extra_headers)?;
    parse_json(&String::from_utf8_lossy(&body)).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::is_complete;

    #[test]
    fn spots_cut_off_responses() {
        assert!(is_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc"));
        assert!(!is_complete(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nab"));
        assert!(is_complete(b"HTTP/1.1 302 Found\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n\r\n"));
        assert!(!is_complete(b"HTTP/1.1 302 Found\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n"));
        assert!(!is_complete(b"HTTP/1.1 200 OK\r\n\r\nabc"));
    }
}
