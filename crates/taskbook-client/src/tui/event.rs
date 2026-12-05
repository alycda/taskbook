use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crossterm::event::{self, KeyEvent};

use crate::config::SupabaseConfig;
use crate::error::{Result, TaskbookError};
use crate::supabase::realtime::{self, RemoteChange, Subscription};

/// Terminal events
#[derive(Debug)]
#[allow(dead_code)]
pub enum Event {
    /// Keyboard input
    Key(KeyEvent),
    /// Terminal resize
    Resize(u16, u16),
    /// Periodic tick for UI updates
    Tick,
    /// Remote data changed (received via SSE)
    DataChanged { archived: bool },
    /// One row changed remotely (Supabase Realtime), already decrypted
    Remote(RemoteChange),
}

/// Global flag to pause event polling (used when launching external editor)
static EVENT_POLLING_PAUSED: AtomicBool = AtomicBool::new(false);

/// Pause the event handler (stops polling for keyboard events)
pub fn pause_event_handler() {
    EVENT_POLLING_PAUSED.store(true, Ordering::SeqCst);
    // Give the event loop time to notice the pause
    thread::sleep(Duration::from_millis(50));
}

/// Resume the event handler
pub fn resume_event_handler() {
    EVENT_POLLING_PAUSED.store(false, Ordering::SeqCst);
}

/// Drain any buffered input events (e.g. stale keystrokes from external editor)
pub fn drain_input_buffer() {
    while event::poll(Duration::from_millis(0)).unwrap_or(false) {
        let _ = event::read();
    }
}

/// Event handler with background thread
pub struct EventHandler {
    receiver: mpsc::Receiver<Event>,
    #[allow(dead_code)]
    handler: thread::JoinHandle<()>,
    #[allow(dead_code)]
    sse_handler: Option<thread::JoinHandle<()>>,
    #[allow(dead_code)]
    realtime: Option<Subscription>,
}

impl EventHandler {
    /// Create a new event handler with the given tick rate in milliseconds
    pub fn new(tick_rate: u64) -> Self {
        let (sender, receiver) = mpsc::channel();
        let handler = spawn_input_thread(sender, tick_rate);

        Self {
            receiver,
            handler,
            sse_handler: None,
            realtime: None,
        }
    }

    /// Create an event handler that also listens for SSE sync notifications.
    pub fn new_with_sse(tick_rate: u64, server_url: String, token: String) -> Self {
        let (sender, receiver) = mpsc::channel();
        let handler = spawn_input_thread(sender.clone(), tick_rate);
        let sse_handler = spawn_sse_thread(sender, server_url, token, SSE_RETRY);

        Self {
            receiver,
            handler,
            sse_handler: Some(sse_handler),
            realtime: None,
        }
    }

    /// Create an event handler fed by a Supabase Realtime subscription.
    pub fn new_with_supabase(tick_rate: u64, cfg: &SupabaseConfig) -> Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let handler = spawn_input_thread(sender.clone(), tick_rate);
        let subscription = realtime::subscribe(cfg, move |change| {
            sender.send(Event::Remote(change)).is_ok()
        })?;

        Ok(Self {
            receiver,
            handler,
            sse_handler: None,
            realtime: Some(subscription),
        })
    }

    /// Get the next event, blocking until one is available
    pub fn next(&self) -> Result<Event> {
        self.receiver
            .recv()
            .map_err(|e| TaskbookError::Tui(e.to_string()))
    }
}

fn spawn_input_thread(sender: mpsc::Sender<Event>, tick_rate: u64) -> thread::JoinHandle<()> {
    let tick_rate = Duration::from_millis(tick_rate);

    thread::spawn(move || loop {
        // Check if we should pause polling
        if EVENT_POLLING_PAUSED.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        if event::poll(tick_rate).unwrap_or(false) {
            // Double-check pause flag after poll returns
            if EVENT_POLLING_PAUSED.load(Ordering::SeqCst) {
                continue;
            }
            match event::read() {
                Ok(event::Event::Key(key))
                    if key.kind == crossterm::event::KeyEventKind::Press
                        && sender.send(Event::Key(key)).is_err() =>
                {
                    break;
                }
                Ok(event::Event::Resize(width, height))
                    if sender.send(Event::Resize(width, height)).is_err() =>
                {
                    break;
                }
                _ => {}
            }
        } else if sender.send(Event::Tick).is_err() {
            break;
        }
    })
}

/// Delay between SSE reconnect attempts.
const SSE_RETRY: Duration = Duration::from_secs(5);

/// Events sent on every successful SSE (re)connect. The stream only carries
/// changes made while it is open, so anything written while it was down
/// (or before the first connect) is missed. Reloading both partitions
/// covers that gap. This is the same as the `Resync` the Realtime path
/// sends on each join.
fn resync_events() -> [Event; 2] {
    [
        Event::DataChanged { archived: false },
        Event::DataChanged { archived: true },
    ]
}

fn spawn_sse_thread(
    sender: mpsc::Sender<Event>,
    server_url: String,
    token: String,
    retry: Duration,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let client = reqwest::blocking::Client::new();
        let url = format!("{}/api/v1/events", server_url.trim_end_matches('/'));

        loop {
            let resp = client
                .get(&url)
                .header("Authorization", format!("Bearer {}", token))
                .header("Accept", "text/event-stream")
                .send();

            match resp {
                Ok(response) if response.status().is_success() => {
                    for event in resync_events() {
                        if sender.send(event).is_err() {
                            return; // TUI closed
                        }
                    }
                    let reader = std::io::BufReader::new(response);
                    let mut current_event = String::new();
                    let mut current_data = String::new();

                    for line in reader.lines() {
                        let line = match line {
                            Ok(l) => l,
                            Err(_) => break, // Connection lost
                        };

                        if let Some(val) = line.strip_prefix("event:") {
                            current_event = val.trim().to_string();
                        } else if let Some(val) = line.strip_prefix("data:") {
                            current_data = val.trim().to_string();
                        } else if line.is_empty() && !current_event.is_empty() {
                            // End of SSE frame — dispatch event
                            if current_event == "data_changed" {
                                let archived = current_data == "archive";
                                if sender.send(Event::DataChanged { archived }).is_err() {
                                    return; // TUI closed
                                }
                            }
                            current_event.clear();
                            current_data.clear();
                        }
                    }
                }
                _ => {} // Connection failed or non-success status
            }

            // Reconnect after delay; exit if TUI has closed (sender dropped)
            thread::sleep(retry);
            if sender.send(Event::Tick).is_err() {
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Minimal SSE server: each connection gets the next body, then is
    /// closed, which forces the client to reconnect.
    fn serve(bodies: Vec<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for body in bodies {
                let (mut conn, _) = listener.accept().unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = conn.read(&mut buf).unwrap();
                    if n == 0 {
                        return;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Connection: close\r\n\r\n{body}"
                );
            }
            // Keep the listener open but unanswered so later reconnects hang
            // instead of erroring into a busy loop.
            thread::sleep(Duration::from_secs(30));
        });
        format!("http://{addr}")
    }

    fn label(e: Event) -> &'static str {
        match e {
            Event::DataChanged { archived: false } => "items",
            Event::DataChanged { archived: true } => "archive",
            _ => "other",
        }
    }

    #[test]
    fn every_successful_connect_reloads_both_partitions() {
        let url = serve(vec![
            "event: data_changed\ndata: items\n\n",
            "event: data_changed\ndata: archive\n\n",
        ]);
        let (tx, rx) = mpsc::channel();
        let _h = spawn_sse_thread(tx, url, "t".into(), Duration::from_millis(50));

        let mut got = Vec::new();
        while got.len() < 6 {
            match rx.recv_timeout(Duration::from_secs(5)) {
                // The reconnect loop also sends Tick to detect a closed TUI.
                Ok(Event::Tick) => {}
                Ok(e) => got.push(label(e)),
                Err(_) => break,
            }
        }
        assert_eq!(
            got,
            [
                "items", "archive", "items", // connect 1: resync, then the event
                "items", "archive", "archive", // reconnect: resync, then the event
            ]
        );
    }
}
