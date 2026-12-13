use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Lightweight OpenHardwareMonitor-compatible HTTP JSON server (`http://127.0.0.1:<port>/data.json`).
///
/// The listener is bound lazily when the server is enabled (so a port
/// conflict at startup does not permanently kill the thread, and the port
/// is not held while the feature is off) and re-bound after accept errors.
pub fn start_web_server(port: u16, json_state: Arc<Mutex<String>>, enabled: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let addr = format!("127.0.0.1:{}", port);
        let mut listener: Option<TcpListener> = None;
        loop {
            if !enabled.load(Ordering::Relaxed) {
                listener = None;
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            if listener.is_none() {
                match TcpListener::bind(&addr) {
                    Ok(l) => {
                        let _ = l.set_nonblocking(true);
                        listener = Some(l);
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
            }
            let Some(l) = listener.as_ref() else {
                continue;
            };
            match l.accept() {
                Ok((mut stream, _)) => {
                    // Bound the time a silent/stalled client can wedge this
                    // single-threaded loop; the request body itself is not
                    // parsed, we only drain it so the response is not lost
                    // to a reset on close.
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                    let mut req_buf = [0u8; 512];
                    let _ = stream.read(&mut req_buf);
                    let body = json_state
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| "{}".into());
                    // No wildcard CORS: telemetry (host/process names) must
                    // not be readable by arbitrary websites just because the
                    // user enabled the local JSON endpoint.
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(80));
                }
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(300));
                    listener = None;
                }
            }
        }
    });
}
