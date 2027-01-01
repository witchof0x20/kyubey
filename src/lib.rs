//! Plans where Nix builds, downloads and transfers should happen.
//!
//! Everything read from a file or another process goes through a full
//! recognizer (`parse`/`TryFrom`) into a typed value before it is used.

pub mod config;
pub mod cores;
pub mod drv;
pub mod exec;
pub mod gather;
pub mod hosts;
pub mod nix;
pub mod plan;
pub mod probe;
pub mod state;
pub mod topology;
pub mod trust;
pub mod types;
