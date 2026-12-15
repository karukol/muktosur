//! Audio engine: Symphonia decoding, ring-buffer plumbing, and outputs.

pub mod decode;
pub mod engine;
pub mod library;
pub mod output;
#[cfg(feature = "alsa")]
pub mod output_alsa;
#[cfg(feature = "pipewire")]
pub mod output_pipewire;
#[cfg(feature = "pulse")]
pub mod output_pulse;
