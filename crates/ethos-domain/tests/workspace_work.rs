use ethos_core::ErrorCode;
use ethos_domain::workspace::{WorkspaceId, owner::WorkspaceOwner, registry::WorkspaceRegistry};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

fn registry() -> (std::path::PathBuf, WorkspaceId, WorkspaceRegistry) {
    let root =
        std::env::temp_dir().join(format!("ethos-workspace-work-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let id = owner.manifest().id;
    owner.close().unwrap();
    let registry = WorkspaceRegistry::discover(&root).unwrap();
    (root, id, registry)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_rejects_overload_without_running_the_operation() {
    let (root, id, registry) = registry();
    let cell = registry.get(id).unwrap();
    let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let active_cell = Arc::clone(&cell);
    let active = tokio::spawn(async move {
        active_cell
            .run(move |_| {
                started_sender.send(()).unwrap();
                release_receiver.recv().unwrap();
                Ok(())
            })
            .await
    });
    started_receiver.await.unwrap();
    let completed = Arc::new(AtomicUsize::new(0));
    let mut queued = Vec::new();
    for _ in 0..15 {
        let cell = Arc::clone(&cell);
        let completed = Arc::clone(&completed);
        queued.push(tokio::spawn(async move {
            cell.run(move |_| {
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await
        }));
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while cell.pending_count().unwrap() != 16 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let rejected = cell.run(|_| Ok(())).await.unwrap_err();
    assert_eq!(rejected.code, ErrorCode::WorkspaceOverloaded);
    assert_eq!(completed.load(Ordering::SeqCst), 0);
    release_sender.send(()).unwrap();
    active.await.unwrap().unwrap();
    for operation in queued {
        operation.await.unwrap().unwrap();
    }
    assert_eq!(completed.load(Ordering::SeqCst), 15);
    registry
        .drain(Instant::now() + Duration::from_secs(2))
        .unwrap();
    registry.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnected_caller_does_not_cancel_accepted_work_or_shutdown_drain() {
    let (root, id, registry) = registry();
    let cell = registry.get(id).unwrap();
    let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let completed_in_work = Arc::clone(&completed);
    let active_cell = Arc::clone(&cell);
    let caller = tokio::spawn(async move {
        active_cell
            .run(move |_| {
                started_sender.send(()).unwrap();
                release_receiver.recv().unwrap();
                completed_in_work.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
    });
    started_receiver.await.unwrap();
    caller.abort();
    let shutdown = std::thread::spawn(move || {
        registry
            .drain(Instant::now() + Duration::from_secs(2))
            .unwrap();
        registry.close().unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!shutdown.is_finished());
    assert!(!completed.load(Ordering::SeqCst));
    release_sender.send(()).unwrap();
    shutdown.join().unwrap();
    assert!(completed.load(Ordering::SeqCst));
    assert_eq!(
        cell.with_owner(|_| Ok(())).unwrap_err().code,
        ErrorCode::Unavailable
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_drain_keeps_workspace_owned_until_accepted_work_finishes() {
    let (root, id, registry) = registry();
    let cell = registry.get(id).unwrap();
    let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let active = tokio::spawn(async move {
        cell.run(move |_| {
            started_sender.send(()).unwrap();
            release_receiver.recv().unwrap();
            Ok(())
        })
        .await
    });
    started_receiver.await.unwrap();
    let (registry, result) = std::thread::spawn(move || {
        let result = registry.drain(Instant::now() + Duration::from_millis(50));
        (registry, result)
    })
    .join()
    .unwrap();
    assert_eq!(result.unwrap_err().code, ErrorCode::DeadlineExpired);
    assert_eq!(
        WorkspaceOwner::open(&root, id).err().unwrap().code,
        ErrorCode::InstanceBusy
    );
    release_sender.send(()).unwrap();
    active.await.unwrap().unwrap();
    registry
        .drain(Instant::now() + Duration::from_secs(2))
        .unwrap();
    registry.close().unwrap();
    WorkspaceOwner::open(&root, id).unwrap().close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
