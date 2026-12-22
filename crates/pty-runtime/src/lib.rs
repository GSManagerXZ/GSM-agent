#[cfg(target_os = "linux")]
pub mod container;
mod model;
mod pty;

pub use model::{
    CreateSpec, ExitInfo, MAX_COLS, MAX_OUTPUT_CHUNKS_PER_READ, MAX_ROWS, OUTPUT_CAPACITY_BYTES,
    OUTPUT_CHUNK_BYTES, OutputBuffer, OutputChunk, RunInfo, RunRef, RunState,
    SUBSCRIPTION_TTL_SECS,
};
#[cfg(any(windows, target_os = "linux"))]
pub use pty::PrivateSession;
pub use pty::Session;
