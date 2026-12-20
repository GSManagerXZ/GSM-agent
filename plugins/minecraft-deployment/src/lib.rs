#![cfg(any(windows, target_os = "linux"))]

mod archive;
mod bedrock;
mod catalog;
mod config;
mod deploy;
mod docker;
mod installer;
mod java;
mod mirror;
mod model;
mod mods;
mod net;
mod paths;
mod service;
mod state;
mod worker;

pub use worker::run;
