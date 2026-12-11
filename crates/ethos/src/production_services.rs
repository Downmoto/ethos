//! Services included in the normal daemon build.

use crate::{
    api::ApiService, control::Control, metadata_service::MetadataService,
    workspace_service::WorkspaceService,
};
use ethos_core::{Error, lifecycle::Service};

pub fn registered(
    control: Control,
    metadata: MetadataService,
    workspace: WorkspaceService,
    api: ApiService,
) -> Result<Vec<Box<dyn Service>>, Error> {
    Ok(vec![
        Box::new(control),
        Box::new(metadata),
        Box::new(workspace),
        Box::new(api),
    ])
}
