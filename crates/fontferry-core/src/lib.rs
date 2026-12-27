#![forbid(unsafe_code)]

mod candidate;
pub mod catalog;
pub mod engine;
pub mod error;
pub mod filesystem;
pub mod network;
mod operation;
pub mod ports;
pub mod version;

pub use candidate::{InstallCandidate, select_release_assets, select_variant_assets};
pub use catalog::*;
pub use engine::*;
pub use error::*;
pub use operation::{OperationGuard, acquire as acquire_operation_lock};
pub use ports::*;
pub use version::*;
