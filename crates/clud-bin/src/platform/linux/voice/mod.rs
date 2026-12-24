//! Audio for [`crate::voice`] on Linux.
//!
//! Linux records through an `arecord` helper process (`linux_capture`) so
//! libasound is loaded only on demand, and cues are the terminal bell.

mod linux_capture;

use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use linux_capture::LinuxCapture;

use crate::sync::Mutex;
use crate::voice::audio::TARGET_SAMPLE_RATE;

/// The terminal bell; Linux plays no tone in-process.
pub fn play_cue(_freq_hz: f32, _duration: Duration) {
    print!("\x07");
    let _ = io::stdout().flush();
}

/// A live `arecord` capture appending 16 kHz mono samples to a shared buffer.
pub struct MicCapture {
    capture: LinuxCapture,
}

impl MicCapture {
    /// Start capturing into `samples`. Returns the capture with its sample
    /// rate and channel count.
    pub fn start(samples: Arc<Mutex<Vec<f32>>>) -> Result<(Self, u32, u16), String> {
        let capture = LinuxCapture::start(samples)?;
        Ok((Self { capture }, TARGET_SAMPLE_RATE, 1))
    }

    /// Stop the helper process and drain its output.
    pub fn stop(self) -> Result<(), String> {
        self.capture.stop()
    }
}
