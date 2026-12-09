//! Small first-party Metal compute boundary for Sage's own inference kernels.
//!
//! The crate intentionally exposes only bounded buffer and packed projection
//! operations. Model parsing, quantization, scheduling, and CPU reference math
//! stay in Sage; this wrapper owns the narrow Objective-C/Metal calls.

#[cfg(target_os = "macos")]
mod native;

#[cfg(target_os = "macos")]
pub use native::{MetalBuffer, MetalContext, MetalKQuantWorkspace, MetalQ4Workspace};

/// Bound the number of prompt activations a packed projection accepts at once.
pub const KQUANT_BATCH_LIMIT: usize = 8;

#[derive(Debug, Clone, Copy)]
pub enum KQuantEncoding {
    Q4K,
    Q6K,
    Bf16,
}

impl KQuantEncoding {
    #[cfg(target_os = "macos")]
    fn block_bytes(self) -> usize {
        match self {
            Self::Q4K => 144,
            Self::Q6K => 210,
            Self::Bf16 => 512,
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod unavailable {
    use std::sync::Arc;

    #[derive(Debug)]
    pub struct MetalContext;

    #[derive(Debug)]
    pub struct MetalBuffer;

    #[derive(Debug)]
    pub struct MetalQ4Workspace;

    #[derive(Debug)]
    pub struct MetalKQuantWorkspace;

    impl MetalContext {
        pub fn shared() -> Result<Arc<Self>, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        pub fn buffer(&self, _bytes: &[u8]) -> Result<MetalBuffer, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        pub fn buffer_private(&self, _bytes: &[u8]) -> Result<MetalBuffer, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        pub fn kquant_workspace(
            &self,
            _max_rows: usize,
            _max_columns: usize,
        ) -> Result<MetalKQuantWorkspace, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        pub fn q4_workspace(
            self: &Arc<Self>,
            _rows: usize,
            _columns: usize,
        ) -> Result<MetalQ4Workspace, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        pub fn q4_batch_workspace(
            self: &Arc<Self>,
            _rows: usize,
            _columns: usize,
            _batch_size: usize,
        ) -> Result<MetalQ4Workspace, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        pub fn q4_batch_workspace_with_tile(
            self: &Arc<Self>,
            _rows: usize,
            _columns: usize,
            _batch_size: usize,
            _batch_tile_size: usize,
        ) -> Result<MetalQ4Workspace, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn project_q4_into(
            &self,
            _weights: &MetalBuffer,
            _scales: &MetalBuffer,
            _rows: usize,
            _columns: usize,
            _group_size: usize,
            _input: &[f32],
            _output: &mut [f32],
            _workspace: &mut MetalQ4Workspace,
        ) -> Result<(), String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn project_q4_profiled(
            &self,
            _weights: &MetalBuffer,
            _scales: &MetalBuffer,
            _rows: usize,
            _columns: usize,
            _group_size: usize,
            _input: &[f32],
            _output: &mut [f32],
            _workspace: &mut MetalQ4Workspace,
        ) -> Result<u64, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn project_q4_rows4_profiled(
            &self,
            _weights: &MetalBuffer,
            _scales: &MetalBuffer,
            _rows: usize,
            _columns: usize,
            _group_size: usize,
            _input: &[f32],
            _output: &mut [f32],
            _workspace: &mut MetalQ4Workspace,
        ) -> Result<u64, String> {
            Err("Sage Metal inference is available only on macOS".into())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn project_q4_batch_into(
            &self,
            _weights: &MetalBuffer,
            _scales: &MetalBuffer,
            _rows: usize,
            _columns: usize,
            _group_size: usize,
            _batch_size: usize,
            _input: &[f32],
            _output: &mut [f32],
            _workspace: &mut MetalQ4Workspace,
        ) -> Result<(), String> {
            Err("Sage Metal inference is available only on macOS".into())
        }
    }

    impl MetalBuffer {
        pub fn byte_len(&self) -> usize {
            0
        }

        pub fn byte(&self, _index: usize) -> Option<u8> {
            None
        }

        pub fn as_bytes(&self) -> Option<&[u8]> {
            None
        }

        pub fn f32(&self, _index: usize) -> Option<f32> {
            None
        }

        pub fn copy_range(&self, _offset: usize, _length: usize) -> Option<Vec<u8>> {
            None
        }
    }

    impl MetalKQuantWorkspace {
        #[allow(clippy::too_many_arguments)]
        pub fn project_into(
            &mut self,
            _weights: &MetalBuffer,
            _encoding: super::KQuantEncoding,
            _rows: usize,
            _columns: usize,
            _selection: Option<&[usize]>,
            _input: &[f32],
            _output: &mut [f32],
        ) -> Result<(), String> {
            Err("Sage Metal inference is available only on macOS".into())
        }
        #[allow(clippy::too_many_arguments)]
        pub fn project_batch_into(
            &mut self,
            _weights: &MetalBuffer,
            _encoding: super::KQuantEncoding,
            _rows: usize,
            _columns: usize,
            _batch: usize,
            _input: &[f32],
            _output: &mut [f32],
        ) -> Result<(), String> {
            Err("Sage Metal inference is available only on macOS".into())
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub use unavailable::{MetalBuffer, MetalContext, MetalQ4Workspace};

/// Report whether the native Metal device and Sage's Q4 kernel can be created.
pub fn is_available() -> bool {
    MetalContext::shared().is_ok()
}
