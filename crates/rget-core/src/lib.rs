//! rget-core: download engine, queue and storage for rget.

pub mod checksum;
pub mod control;
pub mod engine;
pub mod error;
pub mod filename;
pub mod ipc;
pub mod manager;
pub mod model;
pub mod paths;
pub mod store;
pub mod urls;

pub use checksum::{Algo, Checksum};
pub use engine::{Finished, Phase, Progress, Request, RetryPolicy, client, download};
pub use error::Error;
