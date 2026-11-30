//! Services included in the normal daemon build.

use crate::control::Control;
use ethos_core::{Error, lifecycle::Service};

pub fn registered(control: Control) -> Result<Vec<Box<dyn Service>>, Error> {
    Ok(vec![Box::new(control)])
}
