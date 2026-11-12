//! Stand-in for `debug.rs` in builds without the `audio-debug` feature (the station build): no
//! audio recordings. A config with `audio_debug_dir` gets an error in the log and no recordings.

use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stream {
    Mic,
    Wake,
    ToGpt,
}

#[derive(Clone)]
pub struct Debug(());

impl Debug {
    pub fn start(_dir: PathBuf, _mic_rate: u32) -> Result<Debug, String> {
        Err("built without the audio-debug feature".into())
    }
    pub fn write(&self, _stream: Stream, _pcm: &[i16]) {}
}
