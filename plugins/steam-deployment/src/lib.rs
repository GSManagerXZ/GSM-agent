#![cfg(any(windows, target_os = "linux"))]

mod accounts;
mod auth_output;
mod challenge;
mod drive;
#[cfg(target_os = "linux")]
mod linux;
mod service;
mod steamcmd;
mod storage;
#[cfg(windows)]
mod windows;
mod worker;

pub use worker::run;
