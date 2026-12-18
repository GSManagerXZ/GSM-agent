#![cfg(any(windows, target_os = "linux"))]

mod accounts;
mod auth_output;
mod challenge;
mod config;
mod drive;
mod launch;
#[cfg(target_os = "linux")]
mod linux;
mod policy;
mod service;
mod steamcmd;
mod storage;
mod vdf;
#[cfg(windows)]
mod windows;
mod worker;

pub use worker::run;
