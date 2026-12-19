//! Process fault fixtures compiled only with the `test-fixtures` feature.

use ethos_core::{
    Error, ErrorCode,
    lifecycle::{Service, ServiceSpec, StopOutcome},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static METADATA_DOWNLOADS: AtomicUsize = AtomicUsize::new(0);

pub async fn ollama_discovery(
    provider: &model_provider::provider::OllamaProvider,
    model: &str,
    credential: Option<&[u8]>,
    deadline: Instant,
) -> Result<model_provider::metadata::ProviderMetadata, model_provider::Error> {
    if std::env::var("ETHOS_TEST_OLLAMA").as_deref() == Ok("real") {
        return provider.discover_until(model, credential, deadline).await;
    }
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if model.starts_with("missing/") {
        return Err(model_provider::Error::new(
            model_provider::ErrorCode::MetadataUnavailable,
            "missing model fixture",
        ));
    }
    if let Ok(path) = std::env::var("ETHOS_TEST_OLLAMA_REQUESTS") {
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap(),
            "{model}"
        )
        .unwrap();
    }
    match std::env::var("ETHOS_TEST_OLLAMA").as_deref() {
        Ok("offline") => {
            return Err(model_provider::Error::new(
                model_provider::ErrorCode::MetadataUnavailable,
                "Ollama offline fixture",
            ));
        }
        Ok("sequence") if call == 2 => {
            return Err(model_provider::Error::new(
                model_provider::ErrorCode::MetadataUnavailable,
                "Ollama offline fixture",
            ));
        }
        Ok("slow") => {
            tokio::time::sleep_until(deadline.into()).await;
            return Err(model_provider::Error::new(
                model_provider::ErrorCode::MetadataUnavailable,
                "Ollama discovery timed out",
            ));
        }
        _ => (),
    }
    Ok(model_provider::metadata::ProviderMetadata {
        model: model.into(),
        native_context_tokens: Some(131072),
        configured_context_tokens: Some(8192),
        observed_context_tokens: Some(if call > 1 { 2048 } else { 4096 }),
        tokenizer: None,
        capabilities: Some(vec!["completion".into()]),
    })
}

/// Process fixtures exercise lifecycle faults without contacting upstream.
pub async fn metadata_download(
    etag: Option<String>,
) -> Result<model_provider::metadata::download::Download, Error> {
    use model_provider::metadata::download::Download;
    let call = METADATA_DOWNLOADS.fetch_add(1, Ordering::Relaxed) + 1;
    if let Ok(path) = std::env::var("ETHOS_TEST_METADATA_REQUESTS") {
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap(),
            "{}",
            etag.as_deref().unwrap_or("none")
        )
        .unwrap();
    }
    let behaviour = std::env::var("ETHOS_TEST_METADATA");
    match behaviour.as_deref() {
        Ok("offline") => {
            return Err(Error::new(
                ErrorCode::Unavailable,
                "metadata offline fixture",
            ));
        }
        Ok("slow") => return std::future::pending().await,
        Ok("reload-sequence") if call == 2 => {
            return Err(Error::new(
                ErrorCode::Unavailable,
                "metadata offline fixture",
            ));
        }
        Ok("reload-slow") if call > 1 => return std::future::pending().await,
        Ok("reload-delayed") if call > 1 => tokio::time::sleep(Duration::from_millis(100)).await,
        _ => (),
    }
    if etag.as_deref() == Some("\"fixture\"") {
        return Ok(Download::NotModified);
    }
    let changed = matches!(
        behaviour.as_deref(),
        Ok("reload-sequence" | "save-block" | "reload-delayed")
    ) && call > 1;
    let document = if changed {
        br#"{"openai":{"id":"openai","models":{"fixture":{"id":"fixture","type":"chat","limit":{"input":4096},"api":{"chat-completions":{}}}}}}"#
            .to_vec()
    } else {
        br#"{"openai":{"id":"openai","models":{"fixture":{"id":"fixture","type":"chat","api":{"chat-completions":{}}}}}}"#.to_vec()
    };
    Ok(Download::Updated {
        document,
        etag: Some(
            if changed {
                "\"fixture-2\""
            } else {
                "\"fixture\""
            }
            .into(),
        ),
    })
}

pub fn before_metadata_save() {
    if std::env::var("ETHOS_TEST_METADATA").as_deref() == Ok("startup-save-block")
        && METADATA_DOWNLOADS.load(Ordering::Relaxed) == 1
    {
        let signal =
            std::path::PathBuf::from(std::env::var_os("ETHOS_TEST_METADATA_SIGNAL").unwrap());
        std::fs::write(&signal, b"entered").unwrap();
        let release = signal.with_extension("release");
        let deadline = Instant::now() + Duration::from_secs(8);
        while !release.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if std::env::var("ETHOS_TEST_METADATA").as_deref() == Ok("save-block")
        && METADATA_DOWNLOADS.load(Ordering::Relaxed) > 1
    {
        std::fs::write(
            std::env::var("ETHOS_TEST_METADATA_SIGNAL").unwrap(),
            b"entered",
        )
        .unwrap();
        std::thread::sleep(Duration::from_secs(10));
    }
}

pub fn after_lock() {
    if matches!(
        std::env::var("ETHOS_TEST_FAULT").as_deref(),
        Ok("after_lock")
    ) {
        std::process::abort();
    }
}

pub fn before_clean_commit() {
    if matches!(
        std::env::var("ETHOS_TEST_FAULT").as_deref(),
        Ok("before_clean_commit")
    ) {
        std::process::abort();
    }
}

pub fn with_faults(mut services: Vec<Box<dyn Service>>) -> Result<Vec<Box<dyn Service>>, Error> {
    match std::env::var("ETHOS_TEST_FAULT") {
        Ok(value) if value == "after_dirty_commit" => std::process::abort(),
        Ok(value) if value == "during_stop" => services.push(Box::new(FaultService::DuringStop)),
        Ok(value) if value == "stop_ignores_deadline" => {
            services.push(Box::new(FaultService::StopIgnoresDeadline));
        }
        Ok(value) if value == "after_control_bind" => {
            services.push(Box::new(FaultService::AfterControlBind));
        }
        Ok(value) if value == "optional_start_failure" => {
            services.push(Box::new(FaultService::OptionalStartFailure));
        }
        Ok(value) if value == "during_recovery" => {
            services.push(Box::new(FaultService::DuringRecovery));
        }
        Ok(value) if value == "recovery_order" => {
            services.push(Box::new(FaultService::RecoveryOrder));
            services.push(Box::new(FaultService::RecoveryDependent));
        }
        Ok(value) if value == "critical_recovery_failure" => {
            services.push(Box::new(FaultService::CriticalRecoveryFailure));
        }
        Ok(value) if value == "unresolved_recovery_stop" => {
            services.push(Box::new(FaultService::UnresolvedRecoveryStop));
        }
        Ok(value)
            if matches!(
                value.as_str(),
                "delay_session_create"
                    | "block_session_create"
                    | "api_exit"
                    | "exit_before_provider"
            ) => {}
        Ok(value) if value == "before_clean_commit" => {}
        Ok(value) => {
            return Err(Error::new(
                ErrorCode::InvalidConfig,
                format!("unknown test fault: {value}"),
            ));
        }
        Err(std::env::VarError::NotPresent) => {}
        Err(error) => return Err(Error::new(ErrorCode::InvalidConfig, error.to_string())),
    }
    Ok(services)
}

// Crash after the effective input commits, before preparing or sending a request.
pub fn turn_stages(mut stages: are::pipeline::MiddlewareChain) -> are::pipeline::MiddlewareChain {
    struct ExitBeforeProvider;
    impl are::pipeline::Middleware for ExitBeforeProvider {
        fn pre_provider(
            &self,
            _: ethos_domain::workspace::request::Purpose,
            _: &mut [model_provider::generation::Message],
        ) -> Result<(), Error> {
            std::process::exit(86)
        }
    }
    if std::env::var("ETHOS_TEST_FAULT").as_deref() == Ok("exit_before_provider") {
        stages.push(ExitBeforeProvider);
    }
    stages
}

pub fn before_session_create() {
    match std::env::var("ETHOS_TEST_FAULT").as_deref() {
        Ok("delay_session_create") => {
            signal_session_create();
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok("block_session_create") => {
            signal_session_create();
            std::thread::sleep(Duration::from_secs(10));
        }
        _ => {}
    }
}

fn signal_session_create() {
    let path = std::env::var("ETHOS_TEST_SIGNAL").unwrap();
    std::fs::write(path, b"entered").unwrap();
}

pub fn api_exit_armed() -> bool {
    matches!(std::env::var("ETHOS_TEST_FAULT").as_deref(), Ok("api_exit"))
}

pub async fn wait_api_exit() {
    let trigger = std::env::var("ETHOS_TEST_TRIGGER").unwrap();
    while !std::path::Path::new(&trigger).exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

enum FaultService {
    AfterControlBind,
    DuringStop,
    StopIgnoresDeadline,
    DuringRecovery,
    OptionalStartFailure,
    RecoveryOrder,
    RecoveryDependent,
    CriticalRecoveryFailure,
    UnresolvedRecoveryStop,
}

impl Service for FaultService {
    fn spec(&self) -> ServiceSpec {
        let dependent = matches!(self, Self::RecoveryDependent);
        ServiceSpec {
            name: if dependent {
                "recovery_dependent"
            } else {
                "fault_fixture"
            },
            dependencies: if dependent {
                &["fault_fixture"]
            } else {
                &["control"]
            },
            critical: !matches!(self, Self::OptionalStartFailure),
        }
    }

    fn start(&mut self) -> Result<(), Error> {
        if matches!(self, Self::OptionalStartFailure) {
            return Err(Error::new(ErrorCode::Unavailable, "fixture start failed"));
        }
        if matches!(self, Self::AfterControlBind) {
            std::thread::sleep(Duration::from_secs(10));
        }
        if matches!(self, Self::RecoveryDependent) {
            tracing::info!("fixture dependent started");
        }
        Ok(())
    }

    fn recover(&mut self) -> Result<(), Error> {
        if matches!(
            self,
            Self::CriticalRecoveryFailure | Self::UnresolvedRecoveryStop
        ) {
            return Err(Error::new(
                ErrorCode::CriticalFailure,
                "fixture recovery unresolved",
            ));
        }
        if matches!(self, Self::DuringRecovery) {
            tracing::info!("fixture recovery entered");
            std::thread::sleep(Duration::from_secs(10));
        }
        if matches!(self, Self::RecoveryOrder) {
            tracing::info!("fixture recovery completed");
        }
        Ok(())
    }

    fn health(&self) -> Result<(), Error> {
        Ok(())
    }

    fn stop(&mut self, deadline: Instant) -> Result<StopOutcome, Error> {
        if matches!(self, Self::UnresolvedRecoveryStop) {
            return Ok(StopOutcome::Unknown);
        }
        if matches!(self, Self::StopIgnoresDeadline) {
            std::thread::sleep(Duration::from_secs(10));
            return Ok(StopOutcome::Completed);
        }
        if matches!(self, Self::DuringStop) {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            return Ok(StopOutcome::Unknown);
        }
        Ok(StopOutcome::Completed)
    }
}
