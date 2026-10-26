//! Default-output audio controls. The planner supplies only a bounded numeric
//! request; Core binds the live device, topology and previous values itself.
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::capability::{CapabilityGrant, CapabilityOperation, CapabilityResource};
use crate::domain::{
    Action, ActionProposal, ExpectedOutcome, Provenance, ProvenanceSource, TrustClass,
};
use crate::execution::ExecutionReceipt;
use crate::observation::{Evidence, Observation, Observer};
use crate::{CoreError, CoreResult};

pub const NAMESPACE: &str = "audio.output";
const STEP_TIMEOUT: Duration = Duration::from_millis(100);
// CoreAudio's first read can initialize the hardware service. This read-only
// allowance does not extend the one-use write deadline or retry a mutation.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(500);
const VALUE_EPSILON: f32 = 0.0005;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AudioRequest {
    Volume(f64),
    Delta(f64),
    Muted(bool),
}

impl AudioRequest {
    pub fn from_action(action: &Action) -> CoreResult<Self> {
        let invalid = || {
            CoreError::InvalidAction("Audio output accepts volume 0–100, a nonzero volume_delta from -100 to 100, or mute 0/1".into())
        };
        let Action::ChangeSetting {
            namespace,
            key,
            value,
        } = action
        else {
            return Err(invalid());
        };
        if namespace != NAMESPACE {
            return Err(invalid());
        }
        let number = value
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(invalid)?;
        match key.as_str() {
            "volume" if (0.0..=100.0).contains(&number) => Ok(Self::Volume(number)),
            "volume_delta" if (-100.0..=100.0).contains(&number) && number != 0.0 => {
                Ok(Self::Delta(number))
            }
            "mute" if number == 0.0 || number == 1.0 => Ok(Self::Muted(number == 1.0)),
            _ => Err(invalid()),
        }
    }
    pub fn action(self) -> Action {
        let (key, value) = match self {
            Self::Volume(value) => ("volume", value),
            Self::Delta(value) => ("volume_delta", value),
            Self::Muted(value) => ("mute", f64::from(u8::from(value))),
        };
        Action::ChangeSetting {
            namespace: NAMESPACE.into(),
            key: key.into(),
            value: json!(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelVolume {
    pub channel: u32,
    pub value: f32,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelMute {
    pub channel: u32,
    pub value: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioState {
    pub device_id: u32,
    pub uid_sha256: String,
    pub name: String,
    pub volumes: Vec<ChannelVolume>,
    pub mutes: Vec<ChannelMute>,
}

impl AudioState {
    pub fn validate(&self) -> CoreResult<()> {
        let channels_valid = |channels: Vec<u32>| {
            channels.len() <= 64
                && (channels.is_empty()
                    || channels == [0]
                    || (channels.iter().all(|c| (1..=64).contains(c))
                        && channels.windows(2).all(|v| v[0] < v[1])))
        };
        if self.device_id == 0
            || !crate::features::valid_lower_hex_digest(&self.uid_sha256)
            || self.name.trim().is_empty()
            || self.name.len() > 256
            || self.name.chars().any(char::is_control)
            || !channels_valid(self.volumes.iter().map(|v| v.channel).collect())
            || !channels_valid(self.mutes.iter().map(|v| v.channel).collect())
            || self
                .volumes
                .iter()
                .any(|v| !v.value.is_finite() || !(0.0..=1.0).contains(&v.value))
        {
            return Err(CoreError::VerificationFailed(
                "Default-output audio state is malformed".into(),
            ));
        }
        Ok(())
    }
    fn same_device(&self, other: &Self) -> bool {
        self.device_id == other.device_id
            && self.uid_sha256 == other.uid_sha256
            && self.name == other.name
            && self
                .volumes
                .iter()
                .map(|v| v.channel)
                .eq(other.volumes.iter().map(|v| v.channel))
            && self
                .mutes
                .iter()
                .map(|v| v.channel)
                .eq(other.mutes.iter().map(|v| v.channel))
    }
    pub fn matches(&self, expected: &Self) -> bool {
        self.validate().is_ok()
            && expected.validate().is_ok()
            && self.same_device(expected)
            && self.mutes == expected.mutes
            && self
                .volumes
                .iter()
                .zip(&expected.volumes)
                .all(|(a, b)| (a.value - b.value).abs() <= VALUE_EPSILON)
    }
    pub fn peak_percent(&self) -> Option<f32> {
        self.volumes
            .iter()
            .map(|v| v.value * 100.0)
            .reduce(f32::max)
    }
    pub fn summary(&self) -> String {
        let volume = self
            .peak_percent()
            .map(|v| format!("volume {v:.2}%"))
            .unwrap_or_else(|| "volume unavailable".into());
        let mute = if self.mutes.is_empty() {
            "mute status unavailable"
        } else if self.mutes.iter().all(|v| v.value) {
            "muted"
        } else if self.mutes.iter().all(|v| !v.value) {
            "unmuted"
        } else {
            "partially muted"
        };
        format!("Default output {}: {volume}, {mute}", self.name)
    }
    fn applying(&self, request: AudioRequest) -> CoreResult<Self> {
        self.validate()?;
        let mut result = self.clone();
        match request {
            AudioRequest::Muted(muted) => {
                if self.mutes.is_empty() {
                    return Err(CoreError::ExecutorUnavailable(
                        "The default output has no writable mute control".into(),
                    ));
                }
                for control in &mut result.mutes {
                    control.value = muted;
                }
            }
            AudioRequest::Volume(_) | AudioRequest::Delta(_) => {
                let peak = self.peak_percent().ok_or_else(|| {
                    CoreError::ExecutorUnavailable(
                        "The default output has no writable volume control".into(),
                    )
                })? / 100.0;
                let requested = match request {
                    AudioRequest::Volume(value) => value / 100.0,
                    AudioRequest::Delta(value) => (f64::from(peak) + value / 100.0).clamp(0.0, 1.0),
                    _ => unreachable!(),
                } as f32;
                // Preserve channel balance. A fully silent device has no
                // observable balance, so initialize its channels equally.
                for control in &mut result.volumes {
                    control.value = if peak == 0.0 {
                        requested
                    } else {
                        (control.value / peak * requested).clamp(0.0, 1.0)
                    };
                }
            }
        }
        result.validate()?;
        Ok(result)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioAnchor {
    pub binding_id: Uuid,
    pub expires_at_unix_ms: i64,
    pub before: AudioState,
    pub expected: AudioState,
}
impl AudioAnchor {
    pub fn confirms(&self, state: &AudioState) -> bool {
        let now = Utc::now().timestamp_millis();
        self.binding_id.get_version_num() == 4
            && self.expires_at_unix_ms > now
            && self.expires_at_unix_ms <= now.saturating_add(125_000)
            && self.before.validate().is_ok()
            && self.expected.validate().is_ok()
            && self.before.same_device(&self.expected)
            && state.matches(&self.expected)
    }
    pub fn validate(&self, request: AudioRequest) -> CoreResult<()> {
        let now = Utc::now().timestamp_millis();
        if self.binding_id.get_version_num() != 4
            || self.expires_at_unix_ms <= now
            || self.expires_at_unix_ms > now.saturating_add(125_000)
            || self.expected != self.before.applying(request)?
        {
            return Err(CoreError::CapabilityRejected(
                "Audio preparation is expired or differs from the requested operation".into(),
            ));
        }
        Ok(())
    }
    pub fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let request = AudioRequest::from_action(&proposal.action)?;
        let anchor: Self =
            serde_json::from_str(proposal.metadata.get("audio_output_anchor").ok_or_else(
                || CoreError::CapabilityRejected("Live audio preparation is missing".into()),
            )?)?;
        anchor.validate(request)?;
        if proposal.target_resource != crate::resources::target_resource(&proposal.action) {
            return Err(CoreError::CapabilityRejected(
                "Audio setting resource changed".into(),
            ));
        }
        Ok(anchor)
    }
}

pub trait AudioBackend: Send + Sync {
    fn snapshot(&self) -> CoreResult<AudioState>;
    fn set_volume(&self, device: &AudioState, channel: u32, value: f32) -> CoreResult<()>;
    fn set_mute(&self, device: &AudioState, channel: u32, value: bool) -> CoreResult<()>;
}

pub struct AudioService {
    backend: RwLock<Arc<dyn AudioBackend>>,
    lane: Arc<tokio::sync::Semaphore>,
}
impl Default for AudioService {
    fn default() -> Self {
        Self::with_backend(Arc::new(platform::CoreAudio))
    }
}
struct CancelCall(Arc<AtomicBool>);
impl Drop for CancelCall {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl AudioService {
    pub fn with_backend(backend: Arc<dyn AudioBackend>) -> Self {
        Self {
            backend: RwLock::new(backend),
            lane: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
    #[cfg(test)]
    pub(crate) fn set_backend_for_test(&self, backend: Arc<dyn AudioBackend>) {
        *self.backend.write().unwrap() = backend;
    }
    async fn call<T: Send + 'static>(
        &self,
        timeout: Duration,
        operation: impl FnOnce(&dyn AudioBackend, &AtomicBool) -> CoreResult<T> + Send + 'static,
    ) -> CoreResult<T> {
        let backend = self
            .backend
            .read()
            .map_err(|_| CoreError::Busy("Audio backend lock failed".into()))?
            .clone();
        let lane = self.lane.clone();
        tokio::time::timeout(timeout, async move {
            let permit = lane.acquire_owned().await.map_err(|_| CoreError::Cancelled)?;
            let cancelled = Arc::new(AtomicBool::new(false));
            let guard = CancelCall(cancelled.clone());
            let result = tokio::task::spawn_blocking(move || {
                // Keep the only lane until the native call settles, including
                // after cancellation. A hung driver cannot spawn more workers.
                let _permit = permit;
                if cancelled.load(Ordering::Acquire) { return Err(CoreError::Cancelled); }
                operation(backend.as_ref(), &cancelled)
            }).await.map_err(|_| CoreError::ExecutionFailed("Audio worker exited unexpectedly".into()))?;
            drop(guard);
            result
        }).await.map_err(|_| CoreError::Timeout(format!("Audio did not settle within {} ms. A dispatched change may still finish; inspect the current output before trying again.", timeout.as_millis())))?
    }
    pub async fn snapshot(&self) -> CoreResult<AudioState> {
        self.call(SNAPSHOT_TIMEOUT, |backend, _| {
            let state = backend.snapshot()?;
            state.validate()?;
            Ok(state)
        })
        .await
    }
    async fn readback(&self, anchor: AudioAnchor) -> CoreResult<AudioState> {
        self.call(STEP_TIMEOUT, move |backend, cancelled| {
            let until = std::time::Instant::now() + Duration::from_millis(60);
            loop {
                if cancelled.load(Ordering::Acquire) {
                    return Err(CoreError::Cancelled);
                }
                let state = backend.snapshot()?;
                state.validate()?;
                if state.matches(&anchor.expected) || std::time::Instant::now() >= until {
                    return Ok(state);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .await
    }
    pub async fn prepare(&self, proposal: &mut ActionProposal) -> CoreResult<()> {
        let request = AudioRequest::from_action(&proposal.action)?;
        let before = self.snapshot().await?;
        let anchor = AudioAnchor {
            binding_id: Uuid::new_v4(),
            expires_at_unix_ms: Utc::now().timestamp_millis() + 120_000,
            expected: before.applying(request)?,
            before,
        };
        anchor.validate(request)?;
        proposal.metadata.insert(
            "audio_output_anchor".into(),
            serde_json::to_string(&anchor)?,
        );
        Ok(())
    }
    pub async fn refresh(&self, proposal: &ActionProposal) -> CoreResult<()> {
        let anchor = AudioAnchor::from_proposal(proposal)?;
        if !self.snapshot().await?.matches(&anchor.before) {
            return Err(CoreError::ApprovalRejected(
                "The default output, its controls or audio levels changed while awaiting approval"
                    .into(),
            ));
        }
        Ok(())
    }
    pub async fn execute(
        &self,
        proposal: &ActionProposal,
        capability: &CapabilityGrant,
    ) -> CoreResult<ExecutionReceipt> {
        let Action::ChangeSetting { namespace, key, .. } = &proposal.action else {
            return Err(CoreError::CapabilityRejected(
                "Not an audio setting action".into(),
            ));
        };
        let anchor = AudioAnchor::from_proposal(proposal)?;
        if capability.domain != crate::domain::ExecutionDomain::Native
            || capability.policy_version != crate::contracts::POLICY_VERSION
            || capability.worker_session.is_some()
            || capability.task_id != proposal.task_id
            || capability.action_id != proposal.id
            || capability.expires_at <= Utc::now()
            || capability.revoked
            || capability.remaining_uses != 0
            || capability.resource
                != (CapabilityResource::Setting {
                    namespace: namespace.clone(),
                    key: key.clone(),
                })
            || !capability.operations.contains(&CapabilityOperation::Write)
            || !capability
                .operations
                .contains(&CapabilityOperation::Observe)
            || capability.action_digest != crate::policy::approval_digest(proposal)?
        {
            return Err(CoreError::CapabilityRejected(
                "Audio dispatch requires its exact consumed capability".into(),
            ));
        }
        let binding_id = anchor.binding_id;
        let expiry = capability.expires_at.min(
            chrono::DateTime::from_timestamp_millis(anchor.expires_at_unix_ms).ok_or_else(
                || CoreError::CapabilityRejected("Audio preparation expiry is invalid".into()),
            )?,
        );
        let attempted = self
            .call(STEP_TIMEOUT, move |backend, cancelled| {
                let mut progress = anchor.before.clone();
                if !backend.snapshot()?.matches(&progress) {
                    return Err(CoreError::ApprovalRejected(
                        "Audio changed before dispatch".into(),
                    ));
                }
                let mut attempted = false;
                for index in 0..anchor.expected.volumes.len() {
                    let desired = &anchor.expected.volumes[index];
                    if desired.value == progress.volumes[index].value {
                        continue;
                    }
                    check_dispatch(cancelled, expiry)?;
                    if !backend.snapshot()?.matches(&progress) {
                        return Err(CoreError::ApprovalRejected(
                            "Audio changed during dispatch".into(),
                        ));
                    }
                    check_dispatch(cancelled, expiry)?;
                    backend.set_volume(&progress, desired.channel, desired.value)?;
                    attempted = true;
                    progress.volumes[index].value = desired.value;
                }
                for index in 0..anchor.expected.mutes.len() {
                    let desired = &anchor.expected.mutes[index];
                    if desired.value == progress.mutes[index].value {
                        continue;
                    }
                    check_dispatch(cancelled, expiry)?;
                    if !backend.snapshot()?.matches(&progress) {
                        return Err(CoreError::ApprovalRejected(
                            "Audio changed during dispatch".into(),
                        ));
                    }
                    check_dispatch(cancelled, expiry)?;
                    backend.set_mute(&progress, desired.channel, desired.value)?;
                    attempted = true;
                    progress.mutes[index].value = desired.value;
                }
                Ok(attempted)
            })
            .await?;
        Ok(ExecutionReceipt {
            executor: "macos-core-audio".into(),
            summary:
                "The approved output audio operation was dispatched; awaiting independent readback"
                    .into(),
            transient_data: json!({"binding_id":binding_id,"attempted":attempted}),
            rollback: None,
        })
    }
}
fn check_dispatch(cancelled: &AtomicBool, expiry: chrono::DateTime<Utc>) -> CoreResult<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(CoreError::Cancelled);
    }
    if expiry <= Utc::now() {
        return Err(CoreError::CapabilityRejected(
            "Audio grant expired before dispatch".into(),
        ));
    }
    Ok(())
}

pub struct AudioObserver {
    pub audio: Arc<AudioService>,
    pub inner: Arc<dyn Observer>,
}
#[async_trait]
impl Observer for AudioObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        if !matches!(proposal.action, Action::ChangeSetting { .. }) {
            return self.inner.observe(proposal, receipt).await;
        }
        let anchor = AudioAnchor::from_proposal(proposal)?;
        if proposal.expected_outcome
            != (ExpectedOutcome::AudioOutputChanged {
                anchor: anchor.clone(),
            })
        {
            return Err(CoreError::VerificationFailed(
                "Audio readback does not match the prepared outcome".into(),
            ));
        }
        let state = self.audio.readback(anchor.clone()).await?;
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance {
                source: ProvenanceSource::SageCore,
                trust: TrustClass::Observation,
                source_id: Some(proposal.id.to_string()),
                parent_ids: vec![],
            },
            summary: state.summary(),
            evidence: vec![Evidence::AudioOutputState {
                binding_id: anchor.binding_id,
                state,
            }],
        })
    }
}

#[cfg(target_os = "macos")]
mod platform;
#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;
    pub struct CoreAudio;
    impl AudioBackend for CoreAudio {
        fn snapshot(&self) -> CoreResult<AudioState> {
            Err(CoreError::ExecutorUnavailable(
                "System audio is supported on macOS".into(),
            ))
        }
        fn set_volume(&self, _: &AudioState, _: u32, _: f32) -> CoreResult<()> {
            self.snapshot().map(|_| ())
        }
        fn set_mute(&self, _: &AudioState, _: u32, _: bool) -> CoreResult<()> {
            self.snapshot().map(|_| ())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::ExecutionDomain;
    use std::sync::{Mutex, atomic::AtomicUsize};

    pub(crate) struct FixtureBackend {
        pub state: Mutex<AudioState>,
        pub writes: AtomicUsize,
        pub ignore_writes: AtomicBool,
    }
    impl FixtureBackend {
        pub fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(AudioState {
                    device_id: 42,
                    uid_sha256: "a".repeat(64),
                    name: "Fixture speakers".into(),
                    volumes: vec![ChannelVolume {
                        channel: 0,
                        value: 0.4,
                    }],
                    mutes: vec![ChannelMute {
                        channel: 0,
                        value: false,
                    }],
                }),
                writes: AtomicUsize::new(0),
                ignore_writes: AtomicBool::new(false),
            })
        }
    }
    impl AudioBackend for FixtureBackend {
        fn snapshot(&self) -> CoreResult<AudioState> {
            Ok(self.state.lock().unwrap().clone())
        }
        fn set_volume(&self, device: &AudioState, channel: u32, value: f32) -> CoreResult<()> {
            let mut state = self.state.lock().unwrap();
            if !state.same_device(device) {
                return Err(CoreError::ApprovalRejected("Device changed".into()));
            }
            let control = state
                .volumes
                .iter_mut()
                .find(|v| v.channel == channel)
                .ok_or_else(|| CoreError::CapabilityRejected("Wrong channel".into()))?;
            self.writes.fetch_add(1, Ordering::SeqCst);
            if !self.ignore_writes.load(Ordering::SeqCst) {
                control.value = value;
            }
            Ok(())
        }
        fn set_mute(&self, device: &AudioState, channel: u32, value: bool) -> CoreResult<()> {
            let mut state = self.state.lock().unwrap();
            if !state.same_device(device) {
                return Err(CoreError::ApprovalRejected("Device changed".into()));
            }
            let control = state
                .mutes
                .iter_mut()
                .find(|v| v.channel == channel)
                .ok_or_else(|| CoreError::CapabilityRejected("Wrong channel".into()))?;
            self.writes.fetch_add(1, Ordering::SeqCst);
            if !self.ignore_writes.load(Ordering::SeqCst) {
                control.value = value;
            }
            Ok(())
        }
    }
    fn proposal(request: AudioRequest) -> ActionProposal {
        let action = request.action();
        ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            target_resource: crate::resources::target_resource(&action),
            action,
            expected_outcome: ExpectedOutcome::UserAnswered,
            provenance: Provenance::user(),
            metadata: Default::default(),
        }
    }
    async fn prepared(audio: &AudioService, request: AudioRequest) -> ActionProposal {
        let mut proposal = proposal(request);
        audio.prepare(&mut proposal).await.unwrap();
        crate::verification::bind_required_outcome(&mut proposal).unwrap();
        proposal
    }
    async fn consumed(proposal: &ActionProposal) -> CapabilityGrant {
        let broker = crate::capability::CapabilityBroker::default();
        let prepared = crate::contracts::PreparedAction::new(proposal, Default::default()).unwrap();
        let grant = broker
            .issue(&prepared, ExecutionDomain::Native)
            .await
            .unwrap();
        broker
            .consume(
                grant.id,
                proposal.task_id,
                proposal.id,
                ExecutionDomain::Native,
            )
            .await
            .unwrap()
    }

    #[test]
    fn system_audio_requests_accept_numeric_bounds_and_reject_other_settings() {
        for request in [
            AudioRequest::Volume(0.0),
            AudioRequest::Volume(37.5),
            AudioRequest::Volume(100.0),
            AudioRequest::Delta(-12.5),
            AudioRequest::Delta(100.0),
            AudioRequest::Muted(true),
            AudioRequest::Muted(false),
        ] {
            assert_eq!(
                AudioRequest::from_action(&request.action()).unwrap(),
                request
            );
            assert!(crate::features::validate_enabled(&request.action()).is_ok());
        }
        for (namespace, key, value) in [
            ("audio.output", "volume", json!(-1)),
            ("audio.output", "volume", json!(101)),
            ("audio.output", "volume", json!("40")),
            ("audio.output", "volume_delta", json!(0)),
            ("audio.output", "mute", json!(2)),
            ("audio.output", "mute", json!(true)),
            ("display", "volume", json!(40)),
            ("audio.input", "volume", json!(40)),
            ("audio.output", "device", json!(1)),
        ] {
            let action = Action::ChangeSetting {
                namespace: namespace.into(),
                key: key.into(),
                value,
            };
            assert!(AudioRequest::from_action(&action).is_err(), "{action:?}");
            assert!(
                crate::features::validate_enabled(&action).is_err(),
                "{action:?}"
            );
        }
    }
    #[test]
    fn system_audio_preserves_channel_balance_and_clamps_relative_values() {
        let backend = FixtureBackend::new();
        let mut state = backend.snapshot().unwrap();
        state.volumes = vec![
            ChannelVolume {
                channel: 1,
                value: 0.2,
            },
            ChannelVolume {
                channel: 2,
                value: 0.4,
            },
        ];
        let adjusted = state.applying(AudioRequest::Volume(30.0)).unwrap();
        assert!((adjusted.volumes[0].value - 0.15).abs() < VALUE_EPSILON);
        assert!((adjusted.volumes[1].value - 0.3).abs() < VALUE_EPSILON);
        assert_eq!(adjusted.mutes, state.mutes);
        assert_eq!(
            state.applying(AudioRequest::Muted(true)).unwrap().volumes,
            state.volumes
        );
        let silent = state.applying(AudioRequest::Delta(-100.0)).unwrap();
        assert!(silent.volumes.iter().all(|v| v.value == 0.0));
        assert!(
            silent
                .applying(AudioRequest::Delta(25.0))
                .unwrap()
                .volumes
                .iter()
                .all(|v| v.value == 0.25)
        );
        assert_eq!(
            state.applying(AudioRequest::Delta(100.0)).unwrap().volumes[1].value,
            1.0
        );
        state.volumes.swap(0, 1);
        assert!(state.validate().is_err());
        state.volumes = vec![ChannelVolume {
            channel: 0,
            value: f32::NAN,
        }];
        assert!(state.validate().is_err());
        state.volumes.clear();
        assert!(state.applying(AudioRequest::Volume(40.0)).is_err());
        state.mutes.clear();
        assert!(state.applying(AudioRequest::Muted(true)).is_err());
    }
    #[tokio::test]
    async fn system_audio_binds_preparation_and_requires_exact_consumed_grant() {
        let backend = FixtureBackend::new();
        let audio = AudioService::with_backend(backend.clone());
        let p = prepared(&audio, AudioRequest::Volume(37.5)).await;
        let grant = consumed(&p).await;
        for variant in 0..10 {
            let mut bad = grant.clone();
            match variant {
                0 => bad.remaining_uses = 1,
                1 => bad.action_digest = "b".repeat(64),
                2 => bad.action_id = Uuid::new_v4(),
                3 => bad.revoked = true,
                4 => {
                    bad.operations.remove(&CapabilityOperation::Observe);
                }
                5 => {
                    bad.resource = CapabilityResource::Setting {
                        namespace: "audio.output".into(),
                        key: "mute".into(),
                    };
                }
                6 => bad.expires_at = Utc::now() - chrono::Duration::seconds(1),
                7 => bad.policy_version += 1,
                8 => bad.worker_session = Some("other-worker".into()),
                _ => bad.domain = ExecutionDomain::Browser,
            };
            assert!(audio.execute(&p, &bad).await.is_err());
            assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        }
        let anchor = AudioAnchor::from_proposal(&p).unwrap();
        let mut bad = anchor.clone();
        bad.expected.volumes[0].value = 0.8;
        assert!(bad.validate(AudioRequest::Volume(37.5)).is_err());
        let mut bad = anchor.clone();
        bad.expires_at_unix_ms = Utc::now().timestamp_millis() - 1;
        assert!(!bad.confirms(&anchor.expected));
        let mut bad = anchor.expected.clone();
        bad.uid_sha256 = "b".repeat(64);
        assert!(!anchor.confirms(&bad));
        let mut changed = p.clone();
        changed.target_resource = "other".into();
        assert!(AudioAnchor::from_proposal(&changed).is_err());
        audio.execute(&p, &grant).await.unwrap();
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
        assert!(anchor.confirms(&backend.snapshot().unwrap()));
    }
    #[tokio::test]
    async fn system_audio_readback_is_independent_and_bound_to_the_outcome() {
        for ignore in [false, true] {
            let backend = FixtureBackend::new();
            let audio = Arc::new(AudioService::with_backend(backend.clone()));
            let p = prepared(&audio, AudioRequest::Volume(37.5)).await;
            let grant = consumed(&p).await;
            backend.ignore_writes.store(ignore, Ordering::SeqCst);
            let receipt = audio.execute(&p, &grant).await.unwrap();
            let observer = AudioObserver {
                audio,
                inner: Arc::new(crate::observation::DeterministicObserver),
            };
            let observed = observer.observe(&p, &receipt).await.unwrap();
            assert_eq!(
                crate::verification::Verifier
                    .verify(&p.expected_outcome, &observed)
                    .is_ok(),
                !ignore
            );
            let mut wrong = observed.clone();
            if let Evidence::AudioOutputState { binding_id, .. } = &mut wrong.evidence[0] {
                *binding_id = Uuid::new_v4();
            }
            assert!(
                crate::verification::Verifier
                    .verify(&p.expected_outcome, &wrong)
                    .is_err()
            );
            let mut wrong = p.clone();
            wrong.expected_outcome = ExpectedOutcome::UserAnswered;
            assert!(observer.observe(&wrong, &receipt).await.is_err());
        }
    }
    #[tokio::test]
    async fn system_audio_changed_state_prevents_dispatch_and_ownership_serializes_keys() {
        let backend = FixtureBackend::new();
        let audio = AudioService::with_backend(backend.clone());
        let volume = prepared(&audio, AudioRequest::Volume(37.5)).await;
        let mute = prepared(&audio, AudioRequest::Muted(true)).await;
        let first = crate::contracts::PreparedAction::new(&volume, Default::default()).unwrap();
        let second = crate::contracts::PreparedAction::new(&mute, Default::default()).unwrap();
        let ownership = crate::effect_ownership::EffectArbiter::default();
        let held = ownership.acquire_action(&first).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(15), ownership.acquire_action(&second))
                .await
                .is_err()
        );
        drop(held);
        ownership.acquire_action(&second).await.unwrap();
        let grant = consumed(&volume).await;
        backend.state.lock().unwrap().volumes[0].value = 0.6;
        assert!(audio.refresh(&volume).await.is_err());
        assert!(audio.execute(&volume, &grant).await.is_err());
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }
    struct BlockingBackend {
        fixture: Arc<FixtureBackend>,
        block_next: AtomicBool,
        entered: AtomicUsize,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl AudioBackend for BlockingBackend {
        fn snapshot(&self) -> CoreResult<AudioState> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            if self.block_next.swap(false, Ordering::SeqCst) {
                self.release.lock().unwrap().recv().unwrap();
            }
            self.fixture.snapshot()
        }
        fn set_volume(&self, d: &AudioState, c: u32, v: f32) -> CoreResult<()> {
            self.fixture.set_volume(d, c, v)
        }
        fn set_mute(&self, d: &AudioState, c: u32, v: bool) -> CoreResult<()> {
            self.fixture.set_mute(d, c, v)
        }
    }
    #[tokio::test]
    async fn system_audio_timeout_retains_one_worker_lane_until_native_read_settles() {
        let (tx, rx) = std::sync::mpsc::channel();
        let backend = Arc::new(BlockingBackend {
            fixture: FixtureBackend::new(),
            block_next: AtomicBool::new(true),
            entered: AtomicUsize::new(0),
            release: Mutex::new(rx),
        });
        let audio = AudioService::with_backend(backend.clone());
        assert!(matches!(audio.snapshot().await, Err(CoreError::Timeout(_))));
        assert!(matches!(audio.snapshot().await, Err(CoreError::Timeout(_))));
        assert_eq!(backend.entered.load(Ordering::SeqCst), 1);
        tx.send(()).unwrap();
        audio.snapshot().await.unwrap();
        assert_eq!(backend.entered.load(Ordering::SeqCst), 2);
    }
    #[tokio::test]
    async fn system_audio_cold_snapshot_has_a_read_only_initialization_allowance() {
        let (tx, rx) = std::sync::mpsc::channel();
        let backend = Arc::new(BlockingBackend {
            fixture: FixtureBackend::new(),
            block_next: AtomicBool::new(true),
            entered: AtomicUsize::new(0),
            release: Mutex::new(rx),
        });
        let audio = AudioService::with_backend(backend.clone());
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            tx.send(()).unwrap();
        });
        audio.snapshot().await.unwrap();
        release.await.unwrap();
        assert_eq!(backend.fixture.writes.load(Ordering::SeqCst), 0);
        assert!(SNAPSHOT_TIMEOUT > STEP_TIMEOUT);
    }
    #[tokio::test]
    async fn system_audio_cancellation_during_native_read_prevents_late_write() {
        let (tx, rx) = std::sync::mpsc::channel();
        let fixture = FixtureBackend::new();
        let backend = Arc::new(BlockingBackend {
            fixture: fixture.clone(),
            block_next: AtomicBool::new(false),
            entered: AtomicUsize::new(0),
            release: Mutex::new(rx),
        });
        let audio = AudioService::with_backend(backend.clone());
        let p = prepared(&audio, AudioRequest::Volume(37.5)).await;
        let grant = consumed(&p).await;
        backend.block_next.store(true, Ordering::SeqCst);
        assert!(matches!(
            audio.execute(&p, &grant).await,
            Err(CoreError::Timeout(_))
        ));
        tx.send(()).unwrap();
        audio.snapshot().await.unwrap();
        assert_eq!(fixture.writes.load(Ordering::SeqCst), 0);
    }
}
