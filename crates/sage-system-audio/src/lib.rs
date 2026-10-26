//! Narrow safe interface to macOS default-output volume and mute properties.
//! No audio capture, process control, device routing or shell execution.
#![deny(unsafe_op_in_unsafe_fn)]

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    InvalidData(String),
    #[error("{0}")]
    Changed(String),
    #[error("{0}")]
    Rejected(String),
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelVolume {
    pub channel: u32,
    pub value: f32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelMute {
    pub channel: u32,
    pub value: bool,
}
#[derive(Debug, Clone, PartialEq)]
pub struct AudioState {
    pub device_id: u32,
    pub uid_sha256: String,
    pub name: String,
    pub volumes: Vec<ChannelVolume>,
    pub mutes: Vec<ChannelMute>,
}
impl AudioState {
    pub fn validate(&self) -> Result<()> {
        if self.device_id == 0
            || self.uid_sha256.len() != 64
            || !self
                .uid_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || self.name.trim().is_empty()
            || self.name.len() > 256
            || self.name.chars().any(char::is_control)
            || self.volumes.len() > 64
            || self.mutes.len() > 64
            || self
                .volumes
                .iter()
                .any(|v| v.channel > 64 || !v.value.is_finite() || !(0.0..=1.0).contains(&v.value))
            || self.mutes.iter().any(|v| v.channel > 64)
        {
            return Err(Error::InvalidData(
                "Audio output device returned malformed control data".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::CoreAudio;

#[cfg(not(target_os = "macos"))]
pub struct CoreAudio;
#[cfg(not(target_os = "macos"))]
impl CoreAudio {
    pub fn snapshot(&self) -> Result<AudioState> {
        Err(Error::Unavailable("System audio requires macOS".into()))
    }
    pub fn set_volume(&self, _: &AudioState, _: u32, _: f32) -> Result<()> {
        self.snapshot().map(|_| ())
    }
    pub fn set_mute(&self, _: &AudioState, _: u32, _: bool) -> Result<()> {
        self.snapshot().map(|_| ())
    }
}
