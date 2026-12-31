use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;

pub struct WebConfig {
    pub port: u16,
}

/// Spawns the HTTP server on its own thread for the daemon's whole
/// lifetime (like the scheduler thread) — it stays reachable across
/// sleep/wake cycles so people can check status or hit "start" whether
/// the real server is currently up or not.
///
/// `stdin_tx` is the same channel the console-input forwarder and
/// scheduler use; sending "start" through it is picked up by
/// `run_sleep_listener`'s console-poll exactly like someone typing it.
/// `server_running` is used only to render current status on the page —
/// starting when the server's already running is a harmless no-op (the
/// sleep listener isn't even running in that case, so nothing consumes
/// the extra "start" line).
pub fn spawn(config: WebConfig, stdin_tx: Sender<String>, server_running: Arc<AtomicBool>) {
    thread::spawn(move || {
        let listener = match TcpListener::bind(("0.0.0.0", config.port)) {
            Ok(l) => l,
            Err(e) => {
                eprintln!(
                    "[mc-daemon] failed to bind web UI on port {}: {e}",
                    config.port
                );
                eprintln!("[mc-daemon] web UI disabled for this run.");
                return;
            }
        };
        println!("[mc-daemon] web UI listening on :{}", config.port);

        for incoming in listener.incoming() {
            let stream = match incoming {
                Ok(s) => s,
                Err(_) => continue,
            };
            let tx = stdin_tx.clone();
            let running = server_running.clone();
            // Each request gets its own short-lived thread, same
            // fire-and-forget spirit as webhook::notify — a slow or
            // stuck client shouldn't block the next request.
            thread::spawn(move || {
                if let Err(e) = handle_connection(stream, &tx, &running) {
                    eprintln!("[mc-daemon] web UI request error: {e}");
                }
            });
        }
    });
}

fn handle_connection(
    mut stream: TcpStream,
    stdin_tx: &Sender<String>,
    server_running: &Arc<AtomicBool>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut content_length: usize = 0;
    loop {
        let mut header_line = String::new();
        if reader.read_line(&mut header_line)? == 0 {
            break; // connection closed early
        }
        let trimmed = header_line.trim_end();
        if trimmed.is_empty() {
            break; // end of headers
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }

    // Guard against a bogus/huge Content-Length blowing up memory —
    // this form sends no fields.
    let content_length = content_length.min(1 << 16);
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/") => {
            let running = server_running.load(Ordering::SeqCst);
            write_response(&mut stream, 200, "OK", "text/html; charset=utf-8", &render_page(running, None))
        }
        ("POST", "/start") => {
            let running = server_running.load(Ordering::SeqCst);

            if running {
                return write_response(
                    &mut stream,
                    200,
                    "OK",
                    "text/html; charset=utf-8",
                    &render_page(running, Some("Server is already running.")),
                );
            }

            // Same trigger the console's manual-wake command uses — see
            // MANUAL_WAKE_COMMANDS in main.rs / run_sleep_listener's
            // console-poll loop. If the daemon isn't currently in the
            // sleep listener (e.g. sleep mode disabled, or mid-restart),
            // this line is simply never consumed — harmless.
            let _ = stdin_tx.send("start".to_string());

            write_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                &render_page(false, Some("Start requested — the server should be up shortly.")),
            )
        }
        _ => write_response(&mut stream, 404, "Not Found", "text/plain; charset=utf-8", "not found"),
    }
}

fn write_response(
    stream: &mut TcpStream,
    status_code: u16,
    status_text: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status_code} {status_text}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len(),
    );
    stream.write_all(response.as_bytes())
}

fn render_page(running: bool, message: Option<&str>) -> String {
    let status_text = if running { "Running" } else { "Asleep" };
    let status_color = if running { "#57F287" } else { "#99AAB5" };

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
<title>mc-daemon</title>
<style>
  body {{
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    background: #1e1f22;
    color: #dbdee1;
    display: flex;
    align-items: center;
    justify-content: center;
    min-height: 100vh;
    margin: 0;
  }}
  .card {{
    background: #2b2d31;
    border-radius: 12px;
    padding: 32px;
    width: 320px;
    box-shadow: 0 8px 24px rgba(0,0,0,0.4);
  }}
  h1 {{ font-size: 18px; margin: 0 0 4px; }}
  .status {{
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 14px;
    color: {status_color};
    margin-bottom: 20px;
  }}
  .dot {{
    width: 8px; height: 8px; border-radius: 50%;
    background: {status_color};
  }}
  button {{
    width: 100%;
    padding: 10px 12px;
    border-radius: 8px;
    border: none;
    background: #5865F2;
    color: white;
    font-size: 14px;
    font-weight: 600;
    cursor: pointer;
  }}
  button:disabled {{ background: #454952; cursor: default; }}
  .message {{ font-size: 13px; color: #f0b132; margin-top: 12px; }}
</style>
</head>
<body>
  <div class="card">
    <h1>mc-daemon</h1>
    <div class="status"><span class="dot"></span>{status_text}</div>
    <form method="POST" action="/start">
      <button type="submit" {disabled}>Start Server</button>
    </form>
    {message_html}
  </div>
</body>
</html>"#,
        disabled = if running { "disabled" } else { "" },
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}