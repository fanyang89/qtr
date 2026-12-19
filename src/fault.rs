//! Host-side fault healing dispatch. Network and block healers plug in here.
use anyhow::{Result, bail};

use crate::runs::RunFault;

/// Undo a recorded fault using its persisted host-side handle.
pub fn heal_fault(fault: &RunFault) -> Result<()> {
    match fault.kind.as_str() {
        "noop" => {
            if fault.handle == "fail" {
                bail!("simulated noop fault heal failure");
            }
            Ok(())
        }
        other => bail!("unsupported fault kind for heal: {other}"),
    }
}
