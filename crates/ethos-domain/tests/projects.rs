use ethos_core::ErrorCode;
use ethos_domain::workspace::{
    WorkspaceId,
    owner::WorkspaceOwner,
    project::{ProjectId, ProjectIssue},
};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, symlink},
    path::PathBuf,
};

fn root() -> PathBuf {
    let path = std::env::temp_dir().join(format!("ethos-projects-{}", WorkspaceId::generate()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path
}

#[test]
fn projects_are_owned_by_their_workspace_and_default_is_hidden() {
    let root = root();
    let mut first = WorkspaceOwner::create(&root, "First").unwrap();
    let second = WorkspaceOwner::create(&root, "Second").unwrap();
    let project = first.create_project("Research").unwrap();
    assert_eq!(project.workspace_id, first.manifest().id);
    assert_eq!(
        first.projects().unwrap().items.as_slice(),
        std::slice::from_ref(&project)
    );
    assert_eq!(first.project(ProjectId::Default).unwrap().name, "Default");
    assert_eq!(first.project(project.id).unwrap(), project);
    assert!(second.project(project.id).is_err());
    first.close().unwrap();
    second.close().unwrap();
    let reopened = WorkspaceOwner::open(&root, project.workspace_id).unwrap();
    assert_eq!(reopened.projects().unwrap().items, [project]);
    reopened.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn invalid_projects_and_interrupted_creations_are_reported_individually() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "Research").unwrap();
    let healthy = owner.create_project("Healthy").unwrap();
    let damaged = owner.create_project("Damaged").unwrap();
    let projects = root.join(owner.manifest().id.to_string()).join("projects");
    fs::write(
        projects.join(damaged.id.to_string()).join("project.toml"),
        b"invalid",
    )
    .unwrap();
    let interrupted_id = ProjectId::Visible(uuid::Uuid::new_v4());
    fs::DirBuilder::new()
        .mode(0o700)
        .create(projects.join(format!(".creating-{interrupted_id}")))
        .unwrap();

    let workspace_id = owner.manifest().id;
    owner.close().unwrap();
    let reopened = WorkspaceOwner::open(&root, workspace_id).unwrap();
    let listing = reopened.projects().unwrap();
    assert_eq!(listing.items, [healthy]);
    assert!(listing.issues.contains(&ProjectIssue::Invalid {
        id: Some(damaged.id),
        code: ErrorCode::InvalidConfig,
    }));
    assert!(listing.issues.contains(&ProjectIssue::InterruptedCreation {
        id: Some(interrupted_id),
    }));
    assert_eq!(listing.issues.len(), 2);
    reopened.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejects_unsafe_ids_and_project_files() {
    for invalid in [
        "../outside",
        "DEFAULT",
        "1234",
        "00000000000000000000000000000000",
    ] {
        assert!(invalid.parse::<ProjectId>().is_err());
    }
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "First").unwrap();
    let project = owner.create_project("Research").unwrap();
    let path = root
        .join(owner.manifest().id.to_string())
        .join("projects")
        .join(project.id.to_string());
    let manifest = path.join("project.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        original.replace(
            &project.id.to_string(),
            &WorkspaceId::generate().to_string(),
        ),
    )
    .unwrap();
    assert!(owner.project(project.id).is_err());
    fs::write(&manifest, original).unwrap();
    let backup = path.join("project.backup");
    fs::rename(&manifest, &backup).unwrap();
    symlink(&backup, &manifest).unwrap();
    assert!(owner.project(project.id).is_err());
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rejects_a_modified_default_project_on_discovery() {
    let root = root();
    let owner = WorkspaceOwner::create(&root, "First").unwrap();
    let id = owner.manifest().id;
    owner.close().unwrap();
    let manifest = root
        .join(id.to_string())
        .join("projects/default/project.toml");
    fs::write(
        manifest,
        "schema_version = 1\nid = \"default\"\nname = \"Renamed\"\n",
    )
    .unwrap();
    assert!(WorkspaceOwner::open(&root, id).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn rename_checks_revisions_and_preserves_a_complete_manifest() {
    let root = root();
    let mut owner = WorkspaceOwner::create(&root, "First").unwrap();
    let project = owner.create_project("Original").unwrap();
    let first_reader = owner.project(project.id).unwrap();
    let second_reader = owner.project(project.id).unwrap();
    let renamed = owner
        .rename_project(project.id, first_reader.revision, "Updated")
        .unwrap();
    assert_ne!(renamed.revision, first_reader.revision);
    assert_eq!(
        owner
            .rename_project(project.id, second_reader.revision, "Stale")
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    assert_eq!(owner.project(project.id).unwrap().name, "Updated");
    assert_eq!(
        owner
            .rename_project(
                ProjectId::Default,
                owner.project(ProjectId::Default).unwrap().revision,
                "Changed"
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidRequest
    );

    let directory = root
        .join(owner.manifest().id.to_string())
        .join("projects")
        .join(project.id.to_string());
    let manifest = directory.join("project.toml");
    let human_edit = fs::read_to_string(&manifest)
        .unwrap()
        .replace("Updated", "Human edit");
    fs::write(&manifest, human_edit).unwrap();
    assert_eq!(
        owner
            .rename_project(project.id, renamed.revision, "Overwrite")
            .unwrap_err()
            .code,
        ErrorCode::StaleRevision
    );
    fs::write(directory.join(".replacing-interrupted"), b"incomplete").unwrap();
    assert_eq!(owner.project(project.id).unwrap().name, "Human edit");
    owner.close().unwrap();
    fs::remove_dir_all(root).unwrap();
}
