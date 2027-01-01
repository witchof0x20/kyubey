//! Plans where Nix builds, downloads and transfers should happen.
//!
//! Everything read from a file or another process goes through a full
//! recognizer (`parse`/`TryFrom`) into a typed value before it is used.

pub mod config;
pub mod cores;
pub mod direct;
pub mod drv;
pub mod exec;
pub mod gather;
pub mod history;
pub mod hosts;
pub mod hydra;
pub mod inputs;
pub mod link;
pub mod machines;
pub mod nix;
pub mod plan;
pub mod prefetch;
pub mod probe;
pub mod receive;
pub mod reuse;
pub mod run;
pub mod runlog;
pub mod state;
pub mod timings;
pub mod topology;
pub mod transfer;
pub mod trust;
pub mod types;
pub mod ui;
