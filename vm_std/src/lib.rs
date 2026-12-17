pub mod json;
pub mod poller;

use vm_core::{SetupError, VM};

/// Install all core standard-library host modules (`JSON`, `poller`) onto `vm`.
pub fn install(vm: &mut VM) -> Result<(), SetupError> {
    json::install(vm)?;
    poller::install(vm)?;
    Ok(())
}
