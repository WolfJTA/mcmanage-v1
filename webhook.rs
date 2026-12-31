use std::thread;
use std::time::Duration;

#[derive(Clone)]
pub struct WebhookConfig {
    pub url: String,
    /// Optional friendly name shown as the webhook message's username
    /// (Discord lets any webhook post under a custom display name).
    pub username: Option<String>,
}

/// The lifecycle events the daemon can announce. Each maps to a distinct
/// message + color so they're easy to scan in a Discord channel.
pub enum Event<'a> {
    Sleeping { motd: &'a str },
    Waking,
    ServerStopped,
    Crashed { exit_code: Option<i32> },
    RestartCommandSeen,
    ScheduledRestartWarning { seconds_left: u64 },
    ScheduledRestartTriggered { at: &'a str },
}

impl Event<'_> {
    fn title_and_color(&self) -> (&'static str, u32) {
        match self {
            Event::Sleeping { .. } => ("Server sleeping", 0x5865F2), // blurple
            Event::Waking => ("Waking up", 0xFEE75C),               // yellow
            Event::ServerStopped => ("Server stopped", 0x99AAB5),   // grey
            Event::Crashed { .. } => ("Server crashed", 0xED4245),  // red
            Event::RestartCommandSeen => ("Restart requested", 0xEB459E), // pink
            Event::ScheduledRestartWarning { .. } => ("Restart warning", 0xFEE75C),
            Event::ScheduledRestartTriggered { .. } => ("Scheduled restart", 0x5865F2),
        }
    }

    fn description(&self) -> String {
        match self {
            Event::Sleeping { motd } => {
                format!("Listening for joins. MOTD: `{}`", motd.replace('\n', " / "))
            }
            Event::Waking => "A player tried to join — launching the server.".to_string(),
            Event::ServerStopped => {
                "Server process exited normally, no restart pending.".to_string()
            }
            Event::Crashed { exit_code } => match exit_code {
                Some(code) => format!("Server process exited with code {code}."),
                None => "Server process exited abnormally (no exit code).".to_string(),
            },
            Event::RestartCommandSeen => {
                "Restart sentinel found — relaunching the server.".to_string()
            }
            Event::ScheduledRestartWarning { seconds_left } => {
                format!("Scheduled restart in {seconds_left}s — broadcasting warning in-game.")
            }
            Event::ScheduledRestartTriggered { at } => {
                format!("Scheduled restart time ({at}) reached — restarting now.")
            }
        }
    }
}

/// Sends a Discord notification in the background. Returns immediately;
/// does not block on network I/O. `config` is `None` when the webhook
/// feature is disabled — calls are then a harmless no-op, so call sites
/// don't need to branch on whether webhooks are configured.
pub fn notify(config: &Option<WebhookConfig>, event: Event<'static>) {
    let Some(cfg) = config.clone() else {
        return;
    };

    thread::spawn(move || {
        let (title, color) = event.title_and_color();
        let description = event.description();
        let username = cfg.username.clone().unwrap_or_else(|| "mc-daemon".to_string());

        let payload = format!(
            r#"{{"username":"{username}","embeds":[{{"title":"{title}","description":"{description}","color":{color}}}]}}"#,
            username = json_escape(&username),
            title = json_escape(title),
            description = json_escape(&description),
            color = color,
        );

        if let Err(e) = send(&cfg.url, &payload) {
            eprintln!("[mc-daemon] webhook notification failed: {e}");
        }
    });
}

fn send(url: &str, json_body: &str) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();

    let response = agent
        .post(url)
        .set("Content-Type", "application/json")
        .send_string(json_body);

    match response {
        Ok(_) => Ok(()),
        // Discord returns 204 No Content on success, which ureq treats as
        // Ok; only genuine HTTP-error or transport-error statuses land
        // here (e.g. 401 bad webhook token, 404 deleted webhook, DNS
        // failure, timeout).
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Err(format!("Discord returned HTTP {code}: {body}"))
        }
        Err(ureq::Error::Transport(t)) => Err(format!("transport error: {t}")),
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
