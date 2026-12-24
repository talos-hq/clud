//! Audio for [`crate::voice`] on macOS.
//!
//! macOS shares the in-process cpal/rodio implementation with Windows.

#[path = "../windows/voice.rs"]
mod cpal_audio;

pub use cpal_audio::{play_cue, MicCapture};
