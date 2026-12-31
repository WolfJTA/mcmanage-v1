//! Chunky helpers for `idle`. Chunky is driven through the server
//! console; the player count comes from a normal server list ping.

use crate::{mc_proto, modrinth};
use std::fs;
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

pub fn world_name(working_dir: &Path) -> String {
    property(working_dir, "level-name").unwrap_or_else(|| "world".to_string())
}

/// The command that starts or resumes generation, if any is left to do.
pub fn next_command(working_dir: &Path, world: &str, radius: u64) -> Option<String> {
    if !installed(working_dir) {
        return None;
    }
    match task_finished(working_dir, world) {
        None => Some(format!("chunky start {world} square 0 0 {radius}")),
        Some(false) => Some(format!("chunky continue {world}")),
        Some(true) => None, // done (or cancelled by hand)
    }
}

fn installed(working_dir: &Path) -> bool {
    fs::read_dir(working_dir.join("plugins"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            name.starts_with("chunky-") && name.ends_with(".jar")
        })
}

/// Reads Chunky's saved task for `world`: None if there isn't one,
/// otherwise whether it's over (Chunky marks those `cancelled=true`).
fn task_finished(working_dir: &Path, world: &str) -> Option<bool> {
    let world_line = format!("world={world}");
    fs::read_dir(working_dir.join("plugins/Chunky/tasks"))
        .ok()?
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .find(|text| text.lines().any(|l| l.trim() == world_line))
        .map(|text| text.lines().any(|l| l.trim() == "cancelled=true"))
}

/// A non-empty value from server.properties.
pub fn property(working_dir: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(working_dir.join("server.properties")).ok()?;
    text.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == key && !v.trim().is_empty()).then(|| v.trim().to_string())
    })
}

pub fn players_online(working_dir: &Path) -> io::Result<u64> {
    let host = property(working_dir, "server-ip").unwrap_or_else(|| "127.0.0.1".to_string());
    let port: u16 = property(working_dir, "server-port")
        .and_then(|p| p.parse().ok())
        .unwrap_or(25565);
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());

    let address = (host.as_str(), port).to_socket_addrs()?.next().ok_or_else(|| bad("no address"))?;
    let timeout = Duration::from_secs(5);
    let mut stream = TcpStream::connect_timeout(&address, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    // Handshake (next state 1 = status), then an empty status request.
    let mut handshake = vec![0x00];
    mc_proto::write_varint(&mut handshake, -1);
    mc_proto::write_string(&mut handshake, &host);
    handshake.extend_from_slice(&port.to_be_bytes());
    mc_proto::write_varint(&mut handshake, 1);
    let mut request = Vec::new();
    mc_proto::write_varint(&mut request, handshake.len() as i32);
    request.extend_from_slice(&handshake);
    request.extend_from_slice(&[0x01, 0x00]);
    stream.write_all(&request)?;

    let (_, body) = mc_proto::read_packet(&mut stream)?;
    let text = mc_proto::read_string(&mut io::Cursor::new(body))?;
    let json = modrinth::parse_json(&text).map_err(|e| bad(&e))?;
    match json.get("players").and_then(|p| p.get("online")) {
        Some(modrinth::Json::Number(n)) => Ok(*n as u64),
        _ => Err(bad("no player count")),
    }
}