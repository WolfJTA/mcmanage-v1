use std::io::{self, Read, Write};

pub fn read_varint<R: Read>(r: &mut R) -> io::Result<i32> {
    let mut value: i32 = 0;
    let mut shift = 0u32;
    loop {
        let mut buf = [0u8; 1];
        r.read_exact(&mut buf)?;
        let byte = buf[0];
        value |= ((byte & 0x7F) as i32) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift >= 35 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "varint too long"));
        }
    }
    Ok(value)
}

pub fn write_varint(out: &mut Vec<u8>, mut value: i32) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value = ((value as u32) >> 7) as i32;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

pub fn read_string<R: Read>(r: &mut R) -> io::Result<String> {
    let len = read_varint(r)? as usize;
    // Guard against a malicious/garbled length blowing up memory.
    if len > 1 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "string too long"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad utf8"))
}

pub fn write_string(out: &mut Vec<u8>, s: &str) {
    write_varint(out, s.len() as i32);
    out.extend_from_slice(s.as_bytes());
}

/// Reads one full length-prefixed packet's body into a buffer, returning
/// (packet_id, remaining_body_bytes_as_cursor).
pub fn read_packet<R: Read>(r: &mut R) -> io::Result<(i32, Vec<u8>)> {
    let len = read_varint(r)? as usize;
    if len > 1 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "packet too long"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let mut cursor = io::Cursor::new(body);
    let id = read_varint(&mut cursor)?;
    let pos = cursor.position() as usize;
    let rest = cursor.into_inner().split_off(pos);
    Ok((id, rest))
}

fn write_packet<W: Write>(w: &mut W, packet_id: i32, body: &[u8]) -> io::Result<()> {
    let mut payload = Vec::new();
    write_varint(&mut payload, packet_id);
    payload.extend_from_slice(body);

    let mut framed = Vec::new();
    write_varint(&mut framed, payload.len() as i32);
    framed.extend_from_slice(&payload);

    w.write_all(&framed)
}

pub struct Handshake {
    pub protocol_version: i32,
    pub server_address: String,
    pub server_port: u16,
    /// 1 = Status (server list ping), 2 = Login, 3 = Transfer (modern, ignore)
    pub next_state: i32,
}

pub fn parse_handshake(body: &[u8]) -> io::Result<Handshake> {
    let mut cursor = io::Cursor::new(body);
    let protocol_version = read_varint(&mut cursor)?;
    let server_address = read_string(&mut cursor)?;
    let mut port_buf = [0u8; 2];
    cursor.read_exact(&mut port_buf)?;
    let server_port = u16::from_be_bytes(port_buf);
    let next_state = read_varint(&mut cursor)?;
    Ok(Handshake {
        protocol_version,
        server_address,
        server_port,
        next_state,
    })
}

/// Sends the Status response (0x00) containing the given JSON string, then
/// reads and echoes back the client's Ping (0x01) so latency shows up
/// correctly in the server list instead of "no response".
pub fn serve_status<S: Read + Write>(stream: &mut S, status_json: &str) -> io::Result<()> {
    // Client sends an empty Status Request (0x00) first.
    let (_id, _body) = read_packet(stream)?;

    let mut resp_body = Vec::new();
    write_string(&mut resp_body, status_json);
    write_packet(stream, 0x00, &resp_body)?;

    // Client may send a Ping (0x01) with an 8-byte payload we must echo.
    // Not all clients bother (they just close after Status); ignore errors.
    if let Ok((id, body)) = read_packet(stream) {
        if id == 0x01 {
            let _ = write_packet(stream, 0x01, &body);
        }
    }

    Ok(())
}

/// Sends a Login Disconnect (0x00 in login state) with a kick reason.
/// `reason_json` must be a JSON chat component, e.g. `{"text":"..."}`.
pub fn kick_during_login<S: Write>(stream: &mut S, reason_json: &str) -> io::Result<()> {
    let mut body = Vec::new();
    write_string(&mut body, reason_json);
    write_packet(stream, 0x00, &body)
}
