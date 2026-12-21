//! Operational tools for the landing queue.
//!
//! This crate holds read-only checks and helpers shared by `cidq` and scripts:
//! [`waiting`] reports how long each `refs/heads/queue/` ref has waited.
pub mod waiting;
