use std::os::unix::net::UnixListener;
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Read a complete request as the daemon does, then lose the reply after the
/// simulated operation has finished. Keep the connection open through commit.
pub fn lose_reply(listener: &UnixListener, expected: &str, commit: impl FnOnce()) {
    listener.set_nonblocking(true).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = tokio::net::UnixListener::from_std(listener.try_clone().unwrap()).unwrap();
        let mut bytes = Vec::new();
        let _stream = tokio::time::timeout(Duration::from_secs(5), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            (&mut stream)
                .take(64 * 1024 + 1)
                .read_to_end(&mut bytes)
                .await
                .unwrap();
            stream
        })
        .await
        .expect("timed out waiting for a complete control request");
        assert!(bytes.len() <= 64 * 1024);
        let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let op = &request["op"];
        assert!(op == expected || op.get(expected).is_some());
        commit();
    });
}
