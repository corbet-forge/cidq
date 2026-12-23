//! Operational tools for the landing queue.
//!
//! This crate holds read-only checks and helpers shared by `cidq` and scripts:
//! [`waiting`] reports how long each `refs/heads/queue/` ref has waited,
//! [`regen`] rewrites the committed generated files from configured commands, and
//! [`dependents`] says which repositories a change to a producer reaches.
pub mod dependents;
pub mod regen;
pub mod waiting;
