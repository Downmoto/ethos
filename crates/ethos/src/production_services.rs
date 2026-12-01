//! Services included in the normal daemon build.

use crate::{control::Control, workspace_service::WorkspaceService};
use ethos_core::{Error, lifecycle::Service};

pub fn registered(
    control: Control,
    workspace: WorkspaceService,
) -> Result<Vec<Box<dyn Service>>, Error> {
    Ok(vec![Box::new(control), Box::new(workspace)])
}
