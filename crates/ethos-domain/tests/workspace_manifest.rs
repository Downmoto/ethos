use ethos_core::ErrorCode;
use ethos_domain::workspace::{WorkspaceId, owner::WorkspaceOwner};
use std::{fs, os::unix::fs::DirBuilderExt};

#[test]
fn workspace_rename_checks_the_current_file_revision() {
    let root = std::env::temp_dir().join(format!(
        "ethos-workspace-rename-{}",
        WorkspaceId::generate()
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let mut owner = WorkspaceOwner::create(&root, "Original").unwrap();
    let id = owner.manifest().id;
    let first_reader = owner.current_manifest().unwrap();
    let second_reader = owner.current_manifest().unwrap();
    let renamed = owner
        .rename_workspace(first_reader.revision, "Updated")
        .unwrap();
    assert_eq!(renamed.name, "Updated");
    assert_ne!(renamed.revision, first_reader.revision);
    assert_eq!(
        owner
            .rename_workspace(second_reader.revision, "Stale")
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    let manifest_path = root.join(id.to_string()).join("workspace.toml");
    let edited = fs::read_to_string(&manifest_path)
        .unwrap()
        .replace("Updated", "Human edit");
    fs::write(&manifest_path, edited).unwrap();
    assert_eq!(owner.current_manifest().unwrap().name, "Human edit");
    assert_eq!(
        owner
            .rename_workspace(renamed.revision, "Overwrite")
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    owner.close().unwrap();
    let reopened = WorkspaceOwner::open(&root, id).unwrap();
    assert_eq!(reopened.current_manifest().unwrap().name, "Human edit");
    reopened.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
