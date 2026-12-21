#[cfg(not(unix))]
compile_error!("RefreshAgent currently supports macOS and Linux only");
pub mod agent;
pub mod automations;
pub mod cloud;
pub mod config;
pub mod fleet;
pub mod github;
pub mod hq;
pub mod portfolio;
pub mod runner;
pub mod scan;
pub mod service;
pub mod setup;
pub mod ui;
pub mod update;
