//! Services included in the normal daemon build.

use crate::{api::ApiService, control::Control, workspace_service::WorkspaceService};
use ethos_core::{Error, lifecycle::Service};

pub fn registered(
    control: Control,
    workspace: WorkspaceService,
    api: ApiService,
) -> Result<Vec<Box<dyn Service>>, Error> {
    Ok(vec![Box::new(control), Box::new(workspace), Box::new(api)])
}
