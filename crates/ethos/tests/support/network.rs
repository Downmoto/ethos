use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// Gives one test home a distinct loopback address before starting its daemon.
pub fn assign_api_port(home: &Path) -> u16 {
    // Use ports below common ephemeral ranges so restarts can reclaim them.
    static NEXT: OnceLock<Mutex<u16>> = OnceLock::new();
    let next = NEXT.get_or_init(|| Mutex::new(20_000 + (std::process::id() % 10_000) as u16));
    let (reservation, port) = loop {
        let mut candidate = next.lock().unwrap();
        let port = *candidate;
        *candidate = if port == 29_999 { 20_000 } else { port + 1 };
        drop(candidate);
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(reservation) => break (reservation, port),
            Err(error) if error.kind() == ErrorKind::AddrInUse => {}
            Err(error) => panic!("test API port {port}: {error}"),
        }
    };
    let path = home.join("config.toml");
    let config = fs::read_to_string(&path).unwrap();
    let listen = format!("listen = \"127.0.0.1:{port}\"");
    let config = if config.contains("listen = \"127.0.0.1:8765\"") {
        config.replacen("listen = \"127.0.0.1:8765\"", &listen, 1)
    } else {
        format!("{config}\n[api]\n{listen}\n")
    };
    fs::write(path, config).unwrap();
    drop(reservation);
    port
}
