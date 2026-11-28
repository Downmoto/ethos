use ethos_core::{
    Error,
    config::{self, ResolvedConfig},
    health::Health,
    home::Home,
    lifecycle::{Registry, Service, ServiceSpec, StopOutcome},
};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

const MAX_REQUEST: u64 = 64 * 1024;

#[derive(Clone)]
pub struct Control {
    path: PathBuf,
    listener: Arc<Mutex<Option<Arc<UnixListener>>>>,
}

impl Control {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            listener: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn serve(
        &self,
        health: &Health,
        services: &Registry,
        active: &mut ResolvedConfig,
        home: &Home,
    ) -> Result<(), Error> {
        let listener = self
            .listener
            .lock()
            .unwrap()
            .as_ref()
            .cloned()
            .ok_or_else(|| Error::new("critical_failure", "control listener is not started"))?;
        loop {
            let (stream, _) = listener
                .accept()
                .await
                .map_err(|e| Error::new("critical_failure", format!("control accept: {e}")))?;
            if let Err(error) = handle(stream, health, services, active, home).await {
                tracing::warn!(code = error.code, message = %error.message, "control request failed");
            }
        }
    }
}

impl Service for Control {
    fn spec(&self) -> ServiceSpec {
        ServiceSpec {
            name: "control",
            dependencies: &[],
            critical: true,
        }
    }

    fn start(&mut self) -> Result<(), Error> {
        match fs::symlink_metadata(&self.path) {
            Ok(metadata) => {
                let home = fs::metadata(self.path.parent().unwrap().parent().unwrap())
                    .map_err(control_io)?;
                if !metadata.file_type().is_socket() || metadata.uid() != home.uid() {
                    return Err(Error::new(
                        "invalid_config",
                        format!("{} is not an owner-owned socket", self.path.display()),
                    ));
                }
                fs::remove_file(&self.path).map_err(control_io)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(control_io(error)),
        }
        let listener = UnixListener::bind(&self.path).map_err(control_io)?;
        fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600)).map_err(control_io)?;
        *self.listener.lock().unwrap() = Some(Arc::new(listener));
        Ok(())
    }

    fn recover(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        if self.listener.lock().unwrap().is_some() {
            Ok(())
        } else {
            Err(Error::new("unavailable", "control listener is absent"))
        }
    }

    fn stop(&mut self, _: Instant) -> Result<StopOutcome, Error> {
        if self.listener.lock().unwrap().take().is_none() {
            return Ok(StopOutcome::Completed);
        }
        let metadata = fs::symlink_metadata(&self.path).map_err(control_io)?;
        let home =
            fs::metadata(self.path.parent().unwrap().parent().unwrap()).map_err(control_io)?;
        if !metadata.file_type().is_socket() || metadata.uid() != home.uid() {
            return Err(Error::new(
                "invalid_config",
                format!("{} changed type while running", self.path.display()),
            ));
        }
        fs::remove_file(&self.path).map_err(control_io)?;
        Ok(StopOutcome::Completed)
    }
}

async fn handle(
    mut stream: UnixStream,
    health: &Health,
    services: &Registry,
    active: &mut ResolvedConfig,
    home: &Home,
) -> Result<(), Error> {
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(
        Duration::from_secs(5),
        (&mut stream).take(MAX_REQUEST + 1).read_to_end(&mut bytes),
    )
    .await
    .map_err(|_| Error::new("invalid_request", "control request timed out"))?
    .map_err(control_io)?;
    let response = if read as u64 > MAX_REQUEST {
        failure("invalid_request", "control request exceeds 64 KiB")
    } else {
        match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(value)
                if value.as_object().is_some_and(|object| {
                    object.len() == 2
                        && object.get("v").and_then(serde_json::Value::as_u64) == Some(1)
                        && object
                            .get("op")
                            .and_then(serde_json::Value::as_str)
                            .is_some()
                }) =>
            {
                let operation = value["op"].as_str().unwrap();
                let result: Result<serde_json::Value, Error> = match operation {
                    "status" => Ok(serde_json::json!(health.status())),
                    "config_show" => Ok(config_data(active)),
                    "reload" => reload(active, home, health),
                    "maintenance_enter" => health
                        .enter_maintenance()
                        .map(|()| serde_json::json!(health.status())),
                    "maintenance_leave" => health
                        .leave_maintenance(services.critical_healthy())
                        .map(|()| serde_json::json!(health.status())),
                    _ => Err(Error::new("invalid_request", "unknown control operation")),
                };
                match result {
                    Ok(data) => serde_json::json!({"v":1,"ok":true,"data":data}),
                    Err(error) => failure(error.code, &error.message),
                }
            }
            _ => failure("invalid_request", "expected protocol v1 request"),
        }
    };
    let mut output =
        serde_json::to_vec(&response).map_err(|e| Error::new("critical_failure", e.to_string()))?;
    output.push(b'\n');
    stream.write_all(&output).await.map_err(control_io)?;
    stream.shutdown().await.map_err(control_io)
}

fn reload(
    active: &mut ResolvedConfig,
    home: &Home,
    health: &Health,
) -> Result<serde_json::Value, Error> {
    let candidate = config::load_with_sources(&home.path.join("config.toml"))?;
    let fields = config::restart_fields(&active.config, &candidate.config);
    if !fields.is_empty() {
        return Err(Error::new(
            "restart_required",
            format!("restart required for: {}", fields.join(", ")),
        ));
    }
    *active = candidate;
    health.increment_config_generation();
    Ok(serde_json::json!(health.status()))
}

pub fn config_data(active: &ResolvedConfig) -> serde_json::Value {
    serde_json::json!({
        "schema_version": active.config.schema_version,
        "logging_level": active.config.logging.level,
        "logging_source": active.logging_source,
        "grace_seconds": active.config.shutdown.grace_seconds,
        "shutdown_source": active.shutdown_source,
    })
}

fn failure(code: &'static str, message: &str) -> serde_json::Value {
    serde_json::json!({"v":1,"ok":false,"error":{"code":code,"message":message}})
}

pub async fn request(path: &std::path::Path, operation: &str) -> Result<serde_json::Value, Error> {
    let mut stream = UnixStream::connect(path).await.map_err(control_io)?;
    let request = serde_json::json!({"v":1,"op":operation}).to_string();
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(control_io)?;
    stream.shutdown().await.map_err(control_io)?;
    let mut bytes = Vec::new();
    (&mut stream)
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(control_io)?;
    if bytes.len() as u64 > MAX_REQUEST {
        return Err(Error::new("unavailable", "control response exceeds 64 KiB"));
    }
    let response: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| Error::new("unavailable", format!("invalid control response: {e}")))?;
    if response["v"] != 1 {
        return Err(Error::new(
            "unavailable",
            "unsupported control response version",
        ));
    }
    match response["ok"].as_bool() {
        Some(true) => response
            .get("data")
            .cloned()
            .ok_or_else(|| Error::new("unavailable", "control response is missing data")),
        Some(false) => {
            let code = match response["error"]["code"].as_str() {
                Some("invalid_request") => "invalid_request",
                Some("invalid_config") => "invalid_config",
                Some("restart_required") => "restart_required",
                Some("instance_busy") => "instance_busy",
                Some("critical_failure") => "critical_failure",
                Some("deadline_expired") => "deadline_expired",
                _ => "unavailable",
            };
            Err(Error::new(
                code,
                response["error"]["message"]
                    .as_str()
                    .unwrap_or("control request failed"),
            ))
        }
        None => Err(Error::new("unavailable", "control response has no outcome")),
    }
}

fn control_io(error: std::io::Error) -> Error {
    Error::new("unavailable", format!("control socket: {error}"))
}
