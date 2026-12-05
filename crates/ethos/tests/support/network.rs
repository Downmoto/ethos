use std::collections::HashSet;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// Gives one test home a distinct loopback address before starting its daemon.
pub fn assign_api_port(home: &Path) -> u16 {
    static USED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    let (reservation, port) = loop {
        let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reservation.local_addr().unwrap().port();
        if port != 8765
            && USED
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .insert(port)
        {
            break (reservation, port);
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
