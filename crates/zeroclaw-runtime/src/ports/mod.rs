//! Narrow subsystem ports decoupling kernel modules (`agent/`, core `tools/`,
//! `composition`) from optional runtime subsystems (`cron`, `sop`, etc.).

pub mod cron;
pub mod sop;
