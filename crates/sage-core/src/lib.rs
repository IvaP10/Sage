#![forbid(unsafe_code)]

pub mod agency;
pub mod application_target;
pub mod audit;
pub mod authorization;
pub mod browser_launch;
pub mod browser_target;
pub mod capability;
mod commands;
pub mod compiler;
pub mod config;
pub mod context;
pub mod contracts;
pub mod decisions;
#[cfg(debug_assertions)]
pub mod development_profile;
pub mod direct_answers;
pub mod document_cache;
pub mod document_worker_process;
pub mod domain;
pub(crate) mod effect_ownership;
pub mod engine;
pub mod error;
pub mod events;
pub mod execution;
pub mod features;
pub mod file_secret_store;
mod finalization;
pub mod goal_coordinator;
#[cfg(feature = "qwen35-evaluation")]
pub mod inference_lane;
pub mod inference_worker_process;
#[cfg(feature = "qwen35-worker-generate")]
pub mod inference_worker_provider;
pub mod intent;
pub mod interaction_mode;
pub mod ipc;
pub mod journal;
pub mod knowledge;
mod learning;
pub mod model;
pub mod model_configuration;
pub mod network;
pub mod observation;
pub mod openai_provider;
pub mod peer_compute;
pub mod peer_discovery;
mod peer_identity;
mod plan_bindings;
pub mod policy;
mod preparation;
pub mod procedure_stream;
#[cfg(feature = "qwen35-evaluation")]
pub mod qwen35_loader;
pub mod qwen_prompt;
mod receipts;
mod reconciliation;
pub mod redaction;
pub mod resources;
mod runtime;
mod scheduling;
pub mod secrets;
pub mod setup;
pub mod storage;
pub mod task_handoff;
mod transitions;
mod undo;
pub mod vault;
pub mod verification;
pub mod workflows;
pub mod world_model;

pub use engine::{PeerPairingInvitation, SageCore};
pub use error::{CoreError, CoreResult};
