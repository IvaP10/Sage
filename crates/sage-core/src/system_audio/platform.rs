//! Safe conversion boundary to the narrow native audio crate.
use super::*;
pub struct CoreAudio;
fn failure(error: sage_system_audio::Error) -> CoreError {
    match error {
        sage_system_audio::Error::Changed(message) => CoreError::ApprovalRejected(message),
        sage_system_audio::Error::Unavailable(message) => CoreError::ExecutorUnavailable(message),
        sage_system_audio::Error::InvalidData(message) => CoreError::VerificationFailed(message),
        sage_system_audio::Error::Rejected(message) => CoreError::CapabilityRejected(message),
    }
}
fn native(state: &AudioState) -> sage_system_audio::AudioState {
    sage_system_audio::AudioState {
        device_id: state.device_id,
        uid_sha256: state.uid_sha256.clone(),
        name: state.name.clone(),
        volumes: state
            .volumes
            .iter()
            .map(|v| sage_system_audio::ChannelVolume {
                channel: v.channel,
                value: v.value,
            })
            .collect(),
        mutes: state
            .mutes
            .iter()
            .map(|v| sage_system_audio::ChannelMute {
                channel: v.channel,
                value: v.value,
            })
            .collect(),
    }
}
impl AudioBackend for CoreAudio {
    fn snapshot(&self) -> CoreResult<AudioState> {
        let state = sage_system_audio::CoreAudio.snapshot().map_err(failure)?;
        Ok(AudioState {
            device_id: state.device_id,
            uid_sha256: state.uid_sha256,
            name: state.name,
            volumes: state
                .volumes
                .into_iter()
                .map(|v| ChannelVolume {
                    channel: v.channel,
                    value: v.value,
                })
                .collect(),
            mutes: state
                .mutes
                .into_iter()
                .map(|v| ChannelMute {
                    channel: v.channel,
                    value: v.value,
                })
                .collect(),
        })
    }
    fn set_volume(&self, device: &AudioState, channel: u32, value: f32) -> CoreResult<()> {
        sage_system_audio::CoreAudio
            .set_volume(&native(device), channel, value)
            .map_err(failure)
    }
    fn set_mute(&self, device: &AudioState, channel: u32, value: bool) -> CoreResult<()> {
        sage_system_audio::CoreAudio
            .set_mute(&native(device), channel, value)
            .map_err(failure)
    }
}
