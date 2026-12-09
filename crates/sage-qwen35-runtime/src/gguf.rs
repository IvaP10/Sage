//! Resident, packed GGUF projections for Sage's Qwen decoders.
use std::{
    collections::BTreeMap,
    fmt,
    io::{Read, Seek, SeekFrom},
    ops::Range,
    sync::{Arc, Mutex},
};

use sage_metal::{KQuantEncoding, MetalBuffer, MetalContext, MetalKQuantWorkspace};
use sage_model_package::gguf::{
    DigestBoundGguf, Encoding, GgufCursor, GgufReader, Metadata, Tensor, decode_row,
};
use sage_qwen_tokenizer::Qwen35Tokenizer;
use zeroize::Zeroize;

use crate::qwen35::{
    Qwen35DecoderLayer, Qwen35FullAttentionBlock, Qwen35FullAttentionWeights,
    Qwen35LinearAttentionBlock, Qwen35LinearAttentionWeights, Qwen35Mlp, Qwen35ProjectionMatrix,
    Qwen35TextDecoder, Qwen35TokenMixer, SAGE_CONTEXT_LIMIT,
};
use crate::resource::{LOCAL_COMPUTE_BUDGET, MemoryEnvelope};
use crate::{Qwen35Error, Qwen35Result};

#[path = "gguf_vision.rs"]
pub mod vision;

/// A matrix retains the model's original packed weights. A CPU projection
/// expands one row at a time, including when scoring the tied vocabulary.
#[derive(Clone)]
pub struct GgufMatrix {
    pub(crate) rows: usize,
    pub(crate) columns: usize,
    encoding: Encoding,
    stride: usize,
    weight_rows: usize,
    storage: MatrixStorage,
}

#[derive(Clone)]
enum MatrixStorage {
    Snapshot {
        packed: Arc<DigestBoundGguf>,
        start: usize,
    },
    Metal {
        packed: Arc<MetalBuffer>,
        workspace: Arc<Mutex<MetalKQuantWorkspace>>,
        encoding: KQuantEncoding,
    },
}

struct MetalImport {
    context: Arc<MetalContext>,
    workspace: Arc<Mutex<MetalKQuantWorkspace>>,
}

impl MetalImport {
    fn new(maximum_rows: usize, maximum_columns: usize) -> Qwen35Result<Self> {
        let context = MetalContext::shared().map_err(Qwen35Error::ResourceUnavailable)?;
        let workspace = context
            .kquant_workspace(maximum_rows, maximum_columns)
            .map_err(Qwen35Error::ResourceUnavailable)?;
        Ok(Self {
            context,
            workspace: Arc::new(Mutex::new(workspace)),
        })
    }
}

impl fmt::Debug for GgufMatrix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GgufMatrix")
            .field("rows", &self.rows)
            .field("columns", &self.columns)
            .field("encoding", &self.encoding)
            .finish_non_exhaustive()
    }
}

impl GgufMatrix {
    fn new(
        rows: usize,
        columns: usize,
        encoding: Encoding,
        packed: Arc<DigestBoundGguf>,
        span: Range<u64>,
    ) -> Qwen35Result<Self> {
        let stride = usize::try_from(encoding.row_bytes(columns as u64)?)
            .map_err(|_| Qwen35Error::Model("GGUF matrix row length overflow".into()))?;
        if rows == 0
            || columns > 16_384
            || span.end > packed.byte_length()
            || span.end.checked_sub(span.start) != rows.checked_mul(stride).map(|n| n as u64)
        {
            return Err(Qwen35Error::Model(
                "GGUF matrix payload differs from its dimensions".into(),
            ));
        }
        Ok(Self {
            rows,
            columns,
            encoding,
            stride,
            weight_rows: rows,
            storage: MatrixStorage::Snapshot {
                packed,
                start: span.start as usize,
            },
        })
    }

    fn into_metal(mut self, import: &MetalImport) -> Qwen35Result<Self> {
        let encoding = match self.encoding {
            Encoding::Q4K => KQuantEncoding::Q4K,
            Encoding::Q6K => KQuantEncoding::Q6K,
            Encoding::Bf16 => KQuantEncoding::Bf16,
            _ => return Err(incompatible("Metal matrix encoding")),
        };
        let MatrixStorage::Snapshot { packed, start } = &self.storage else {
            return Err(incompatible("duplicate Metal matrix import"));
        };
        let bytes = &packed.as_ref().as_ref()[*start..*start + self.weight_rows * self.stride];
        let packed = import
            .context
            .buffer(bytes)
            .map_err(Qwen35Error::ResourceUnavailable)?;
        self.storage = MatrixStorage::Metal {
            packed: Arc::new(packed),
            workspace: import.workspace.clone(),
            encoding,
        };
        Ok(self)
    }

    pub(crate) fn row_into(&self, row: usize, output: &mut [f32]) -> Qwen35Result<()> {
        if row >= self.rows || output.len() != self.columns {
            output.fill(0.);
            return Err(Qwen35Error::Model(
                "Invalid GGUF matrix row or destination width".into(),
            ));
        }
        if let Err(error) = self.decode_row_into(row, output) {
            output.fill(0.);
            return Err(error);
        }
        Ok(())
    }

    fn decode_row_into(&self, row: usize, output: &mut [f32]) -> Qwen35Result<()> {
        let start = row * self.stride;
        let bytes = match &self.storage {
            MatrixStorage::Snapshot {
                packed,
                start: base,
            } => &packed.as_ref().as_ref()[base + start..base + start + self.stride],
            MatrixStorage::Metal { packed, .. } => {
                let bytes = packed
                    .as_bytes()
                    .ok_or_else(|| incompatible("Metal embedding access"))?;
                &bytes[start..start + self.stride]
            }
        };
        Ok(decode_row(self.encoding, bytes, output)?)
    }

    pub(crate) fn uses_metal(&self) -> bool {
        matches!(self.storage, MatrixStorage::Metal { .. })
    }

    pub(crate) fn project_batch(
        &self,
        input: &[f32],
        batch: usize,
        output: &mut [f32],
    ) -> Qwen35Result<()> {
        if !(1..=sage_metal::KQUANT_BATCH_LIMIT).contains(&batch)
            || input.len() != self.columns * batch
            || output.len() != self.rows * batch
        {
            output.zeroize();
            return Err(Qwen35Error::Model(
                "Invalid GGUF prompt projection batch".into(),
            ));
        }
        if let MatrixStorage::Metal {
            packed,
            workspace,
            encoding,
        } = &self.storage
        {
            let mut workspace = workspace
                .lock()
                .map_err(|_| incompatible("Metal workspace"))?;
            return workspace
                .project_batch_into(
                    packed,
                    *encoding,
                    self.weight_rows,
                    self.columns,
                    batch,
                    input,
                    output,
                )
                .map_err(Qwen35Error::Model);
        }
        for (x, y) in input
            .chunks_exact(self.columns)
            .zip(output.chunks_exact_mut(self.rows))
        {
            self.project_rows(x, None, y)?;
        }
        Ok(())
    }

    pub(crate) fn project_rows(
        &self,
        input: &[f32],
        selection: Option<&[usize]>,
        output: &mut [f32],
    ) -> Qwen35Result<()> {
        let count = selection.map_or(self.rows, <[usize]>::len);
        if input.len() != self.columns
            || input.iter().any(|v| !v.is_finite())
            || count != output.len()
            || selection.is_some_and(|rows| rows.iter().any(|&row| row >= self.rows))
        {
            output.fill(0.);
            return Err(Qwen35Error::Model("Invalid GGUF projection buffers".into()));
        }
        if count == 0 {
            return Ok(());
        }
        if let MatrixStorage::Metal {
            packed,
            workspace,
            encoding,
        } = &self.storage
        {
            let mut workspace = workspace
                .lock()
                .map_err(|_| incompatible("Metal workspace"))?;
            return workspace
                .project_into(
                    packed,
                    *encoding,
                    self.weight_rows,
                    self.columns,
                    selection,
                    input,
                    output,
                )
                .map_err(Qwen35Error::Model);
        }
        let mut weights = vec![0.; self.columns];
        for (index, value) in output.iter_mut().enumerate() {
            let row = selection.map_or(index, |rows| rows[index]);
            if let Err(error) = self.decode_row_into(row, &mut weights) {
                output.fill(0.);
                return Err(error);
            }
            // Independent accumulators permit SIMD without reassociating the
            // reduction or truncating products to half precision.
            let mut sums = [0f64; 8];
            let (weight_chunks, weight_tail) = weights.as_chunks::<8>();
            let (input_chunks, input_tail) = input.as_chunks::<8>();
            for (w, x) in weight_chunks.iter().zip(input_chunks) {
                for i in 0..8 {
                    sums[i] += f64::from(w[i]) * f64::from(x[i]);
                }
            }
            let mut sum: f64 = sums.iter().sum();
            for (&w, &x) in weight_tail.iter().zip(input_tail) {
                sum += f64::from(w) * f64::from(x);
            }
            *value = sum as f32;
            if !value.is_finite() {
                output.fill(0.);
                return Err(Qwen35Error::Model(
                    "GGUF projection produced a non-finite result".into(),
                ));
            }
        }
        Ok(())
    }
}

struct TextGeometry {
    hidden: usize,
    intermediate: usize,
    query_heads: usize,
    kv_heads: usize,
    head_dim: usize,
    rotary: usize,
    theta: f32,
    epsilon: f32,
    recurrent_heads: usize,
    state_dim: usize,
    convolution: usize,
    recurrent: Vec<bool>,
}

fn incompatible(key: &str) -> Qwen35Error {
    Qwen35Error::Model(format!("Unsupported Qwen3.5 GGUF field or tensor: {key}"))
}

impl TextGeometry {
    fn read(index: &mut GgufReader<GgufCursor>, maximum_context: usize) -> Qwen35Result<Self> {
        let fields = index.metadata();
        for (key, expected) in [
            ("general.architecture", "qwen35"),
            ("tokenizer.ggml.model", "gpt2"),
            ("tokenizer.ggml.pre", "qwen35"),
        ] {
            if !matches!(fields.get(key), Some(Metadata::Text(s)) if s == expected) {
                return Err(incompatible(key));
            }
        }
        // A scaling or model variant can have identical shapes and require
        // different math. Interpret only the architecture parameters this
        // decoder handles. General provenance is inert.
        const FIELDS: &[&str] = &[
            "block_count",
            "context_length",
            "embedding_length",
            "feed_forward_length",
            "attention.head_count",
            "attention.head_count_kv",
            "rope.dimension_sections",
            "rope.freq_base",
            "attention.layer_norm_rms_epsilon",
            "attention.key_length",
            "attention.value_length",
            "ssm.conv_kernel",
            "ssm.state_size",
            "ssm.group_count",
            "ssm.time_step_rank",
            "ssm.inner_size",
            "attention.recurrent_layers",
            "full_attention_interval",
            "rope.dimension_count",
        ];
        for key in fields.keys().filter_map(|s| s.strip_prefix("qwen35.")) {
            if !FIELDS.contains(&key) {
                return Err(incompatible(key));
            }
        }
        let number = |key: &str, cap: usize| -> Qwen35Result<usize> {
            match fields.get(&format!("qwen35.{key}")) {
                Some(Metadata::Unsigned(n)) if *n > 0 && *n <= cap as u64 => Ok(*n as usize),
                _ => Err(incompatible(key)),
            }
        };
        let float = |key: &str| -> Qwen35Result<f32> {
            match fields.get(&format!("qwen35.{key}")) {
                Some(Metadata::Float(n)) if (*n as f32).is_finite() && *n > 0. => Ok(*n as f32),
                _ => Err(incompatible(key)),
            }
        };
        let hidden = number("embedding_length", 2048)?;
        let intermediate = number("feed_forward_length", 6144)?;
        let layers = number("block_count", 24)?;
        let query_heads = number("attention.head_count", 16)?;
        let kv_heads = number("attention.head_count_kv", 8)?;
        let head_dim = number("attention.key_length", 256)?;
        let rotary = number("rope.dimension_count", head_dim)?;
        let recurrent_heads = number("ssm.group_count", 16)?;
        let state_dim = number("ssm.state_size", 128)?;
        let convolution = number("ssm.conv_kernel", 8)?;
        let theta = float("rope.freq_base")?;
        let epsilon = float("attention.layer_norm_rms_epsilon")?;
        let interval = number("full_attention_interval", layers)?;
        if number("ssm.time_step_rank", 16)? != recurrent_heads
            || number("ssm.inner_size", 2048)? != recurrent_heads * state_dim
            || number("attention.value_length", 256)? != head_dim
            || !query_heads.is_multiple_of(kv_heads)
            || !layers.is_multiple_of(interval)
            || !rotary.is_multiple_of(2)
            || maximum_context == 0
            || maximum_context > SAGE_CONTEXT_LIMIT as usize
            || maximum_context > number("context_length", 1 << 22)?
            || !matches!(
                fields.get("tokenizer.ggml.add_bos_token"),
                Some(Metadata::Boolean(false))
            )
            || !matches!(
                fields.get("tokenizer.ggml.eos_token_id"),
                Some(Metadata::Unsigned(248046))
            )
            || !matches!(
                fields.get("tokenizer.ggml.padding_token_id"),
                Some(Metadata::Unsigned(248044))
            )
        {
            return Err(incompatible(
                "attention geometry, context or tokenizer framing",
            ));
        }
        let sections = index.read_array("qwen35.rope.dimension_sections")?;
        let mut expected = [0usize; 4];
        for pair in 0..rotary / 2 {
            expected[pair % 3] += 1;
        }
        if sections.len() != 4
            || sections.iter().zip(expected).any(|(value, n)| match value {
                Metadata::Signed(v) => *v != n as i64,
                Metadata::Unsigned(v) => *v != n as u64,
                _ => true,
            })
        {
            return Err(incompatible("rope.dimension_sections"));
        }
        let recurrent: Vec<_> = index
            .read_array("qwen35.attention.recurrent_layers")?
            .into_iter()
            .map(|v| match v {
                Metadata::Boolean(b) => Ok(b),
                _ => Err(incompatible("attention.recurrent_layers")),
            })
            .collect::<Qwen35Result<_>>()?;
        if recurrent.len() != layers
            || recurrent
                .iter()
                .enumerate()
                .any(|(i, &b)| b == (i + 1).is_multiple_of(interval))
        {
            return Err(incompatible("attention.recurrent_layers"));
        }
        Ok(Self {
            hidden,
            intermediate,
            query_heads,
            kv_heads,
            head_dim,
            rotary,
            theta,
            epsilon,
            recurrent_heads,
            state_dim,
            convolution,
            recurrent,
        })
    }

    fn memory_envelope(&self, weights: u64, context: usize) -> MemoryEnvelope {
        let recurrent = self.recurrent.iter().filter(|&&value| value).count();
        let full = self.recurrent.len() - recurrent;
        let kv_elements = full * context * self.kv_heads * self.head_dim * 2;
        let delta_elements = recurrent * self.recurrent_heads * self.state_dim * self.state_dim;
        let convolution_elements =
            recurrent * self.recurrent_heads * self.state_dim * 3 * (self.convolution - 1);
        MemoryEnvelope {
            weights,
            state: ((kv_elements + 2 * (delta_elements + convolution_elements)) * size_of::<f32>())
                as u64,
            activations: 32 * 1024 * 1024,
            // BPE tables, bounded parser allocations, and small tensors.
            runtime: 192 * 1024 * 1024,
        }
    }
}

struct Weights {
    remaining: BTreeMap<String, Tensor>,
    source: Arc<DigestBoundGguf>,
    reader: GgufCursor,
    metal: Option<MetalImport>,
}

impl Weights {
    fn take(&mut self, name: &str, dimensions: &[usize]) -> Qwen35Result<Tensor> {
        let tensor = self
            .remaining
            .remove(name)
            .ok_or_else(|| incompatible(name))?;
        if !tensor
            .dimensions
            .iter()
            .copied()
            .eq(dimensions.iter().map(|&n| n as u64))
        {
            return Err(incompatible(name));
        }
        Ok(tensor)
    }

    fn projection(
        &mut self,
        name: &str,
        rows: usize,
        columns: usize,
    ) -> Qwen35Result<Qwen35ProjectionMatrix> {
        self.packed_projection(name, rows, columns, &[Encoding::Q4K, Encoding::Q6K])
    }

    fn packed_projection(
        &mut self,
        name: &str,
        rows: usize,
        columns: usize,
        accepted: &[Encoding],
    ) -> Qwen35Result<Qwen35ProjectionMatrix> {
        let tensor = self.take(name, &[columns, rows])?;
        if !accepted.contains(&tensor.encoding) {
            return Err(incompatible(name));
        }
        let matrix = GgufMatrix::new(
            rows,
            columns,
            tensor.encoding,
            self.source.clone(),
            tensor.data,
        )?;
        let matrix = match &self.metal {
            Some(metal) => matrix.into_metal(metal)?,
            None => matrix,
        };
        Ok(Qwen35ProjectionMatrix::Gguf(matrix))
    }

    fn values(&mut self, name: &str, dims: &[usize]) -> Qwen35Result<Vec<f32>> {
        let tensor = self.take(name, dims)?;
        if tensor.encoding != Encoding::F32 {
            return Err(incompatible(name));
        }
        let elements = dims.iter().product::<usize>();
        let mut bytes = vec![0; elements * 4];
        self.reader.seek(SeekFrom::Start(tensor.data.start))?;
        self.reader.read_exact(&mut bytes)?;
        let mut values = vec![0.; elements];
        decode_row(Encoding::F32, &bytes, &mut values)?;
        Ok(values)
    }

    fn centered_norm(&mut self, name: &str, width: usize) -> Qwen35Result<Vec<f32>> {
        let mut values = self.values(name, &[width])?;
        // GGUF stores the effective scale. Sage's Qwen RMSNorm applies
        // 1 + weight. The linear-attention gated norm uses its scale directly.
        for w in &mut values {
            *w -= 1.;
        }
        Ok(values)
    }

    fn layer(
        &mut self,
        i: usize,
        g: &TextGeometry,
        context: usize,
    ) -> Qwen35Result<Qwen35DecoderLayer> {
        let name = |suffix: &str| format!("blk.{i}.{suffix}");
        let h = g.hidden;
        let mixer = if g.recurrent[i] {
            let value_width = g.state_dim * g.recurrent_heads;
            let qkv_width = value_width * 3;
            let mut a_log = self.values(&name("ssm_a"), &[g.recurrent_heads])?;
            for a in &mut a_log {
                if *a >= 0. {
                    return Err(incompatible("ssm_a"));
                }
                *a = (-*a).ln();
            }
            let weights = Qwen35LinearAttentionWeights {
                qkv_projection: self.projection(&name("attn_qkv.weight"), qkv_width, h)?,
                gate_projection: self.projection(&name("attn_gate.weight"), value_width, h)?,
                decay_projection: self.projection(
                    &name("ssm_alpha.weight"),
                    g.recurrent_heads,
                    h,
                )?,
                beta_projection: self.projection(&name("ssm_beta.weight"), g.recurrent_heads, h)?,
                convolution: self
                    .values(&name("ssm_conv1d.weight"), &[g.convolution, qkv_width])?,
                a_log,
                dt_bias: self.values(&name("ssm_dt.bias"), &[g.recurrent_heads])?,
                norm_weight: self.values(&name("ssm_norm.weight"), &[g.state_dim])?,
                output_projection: self.projection(&name("ssm_out.weight"), h, value_width)?,
            };
            Qwen35TokenMixer::Linear(Qwen35LinearAttentionBlock::new(
                h,
                g.recurrent_heads,
                g.recurrent_heads,
                g.state_dim,
                g.state_dim,
                g.convolution,
                g.epsilon,
                weights,
            )?)
        } else {
            let q = g.query_heads * g.head_dim;
            let kv = g.kv_heads * g.head_dim;
            let weights = Qwen35FullAttentionWeights {
                query_gate_projection: self.projection(&name("attn_q.weight"), q * 2, h)?,
                key_projection: self.projection(&name("attn_k.weight"), kv, h)?,
                value_projection: self.projection(&name("attn_v.weight"), kv, h)?,
                output_projection: self.projection(&name("attn_output.weight"), h, q)?,
                query_norm_weight: self.centered_norm(&name("attn_q_norm.weight"), g.head_dim)?,
                key_norm_weight: self.centered_norm(&name("attn_k_norm.weight"), g.head_dim)?,
            };
            Qwen35TokenMixer::Full(Qwen35FullAttentionBlock::new(
                h,
                g.query_heads,
                g.kv_heads,
                g.head_dim,
                g.rotary,
                g.theta,
                g.epsilon,
                context,
                weights,
            )?)
        };
        let mlp = Qwen35Mlp::new(
            h,
            g.intermediate,
            self.projection(&name("ffn_gate.weight"), g.intermediate, h)?,
            self.projection(&name("ffn_up.weight"), g.intermediate, h)?,
            self.projection(&name("ffn_down.weight"), h, g.intermediate)?,
        )?;
        Qwen35DecoderLayer::new(
            h,
            g.epsilon,
            self.centered_norm(&name("attn_norm.weight"), h)?,
            self.centered_norm(&name("post_attention_norm.weight"), h)?,
            mixer,
            mlp,
        )
    }
}

fn read_tokenizer(index: &mut GgufReader<GgufCursor>) -> Qwen35Result<Qwen35Tokenizer> {
    for (key, count, ty) in [
        ("tokenizer.ggml.tokens", 248320, 8),
        ("tokenizer.ggml.token_type", 248320, 5),
        ("tokenizer.ggml.merges", 247587, 8),
    ] {
        if !matches!(index.metadata().get(key), Some(Metadata::Array {element_type, count: n, ..}) if *n == count && *element_type == ty)
        {
            return Err(incompatible(key));
        }
    }
    let strings = |index: &mut GgufReader<GgufCursor>, key: &str| -> Qwen35Result<Vec<String>> {
        index
            .read_array(key)?
            .into_iter()
            .map(|s| match s {
                Metadata::Text(s) => Ok(s),
                _ => Err(incompatible(key)),
            })
            .collect()
    };
    let tokens = strings(index, "tokenizer.ggml.tokens")?;
    let types: Vec<_> = index
        .read_array("tokenizer.ggml.token_type")?
        .into_iter()
        .map(|s| match s {
            Metadata::Signed(n) => i32::try_from(n).map_err(|_| incompatible("token type")),
            _ => Err(incompatible("token type")),
        })
        .collect::<Qwen35Result<_>>()?;
    let merges = strings(index, "tokenizer.ggml.merges")?;
    Ok(Qwen35Tokenizer::from_gguf_bpe(tokens, &types, merges)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GgufCompute {
    Cpu,
    Metal,
}

/// Text-only GGUF candidate. The digest must come from the caller's package
/// admission decision. Never executes the model's embedded chat template.
pub struct Qwen35GgufTextModel {
    pub decoder: Qwen35TextDecoder,
    pub tokenizer: Qwen35Tokenizer,
    memory_envelope: MemoryEnvelope,
}

impl Qwen35GgufTextModel {
    pub fn open<R: Read + Seek>(
        source: R,
        expected_sha256: &str,
        maximum_context: usize,
        compute: GgufCompute,
    ) -> Qwen35Result<Self> {
        let packed = DigestBoundGguf::open(
            source,
            expected_sha256,
            sage_model_package::MAX_QWEN35_GGUF_BYTES,
        )?;
        Self::from_verified_weights(packed, maximum_context, compute)
    }

    pub fn from_verified_weights(
        packed: Arc<DigestBoundGguf>,
        maximum_context: usize,
        compute: GgufCompute,
    ) -> Qwen35Result<Self> {
        if packed.byte_length() > sage_model_package::MAX_QWEN35_GGUF_BYTES {
            return Err(incompatible("file size"));
        }
        let mut index = GgufReader::new(packed.reader())?;
        let g = TextGeometry::read(&mut index, maximum_context)?;
        let memory_envelope = g.memory_envelope(packed.byte_length(), maximum_context);
        if memory_envelope.total()? > LOCAL_COMPUTE_BUDGET {
            return Err(Qwen35Error::ResourceUnavailable(
                "Qwen GGUF memory estimate exceeds the local compute budget".into(),
            ));
        }
        let tokenizer = read_tokenizer(&mut index)?;
        let metal = match compute {
            GgufCompute::Cpu => None,
            GgufCompute::Metal => Some(MetalImport::new(
                crate::qwen35::VOCABULARY_SIZE,
                g.intermediate
                    .max(g.hidden)
                    .max(g.state_dim * g.recurrent_heads)
                    .max(g.query_heads * g.head_dim),
            )?),
        };
        let mut weights = Weights {
            remaining: index.tensors().clone(),
            reader: packed.reader(),
            source: packed,
            metal,
        };
        let mut embeddings = weights.projection(
            "token_embd.weight",
            crate::qwen35::VOCABULARY_SIZE,
            g.hidden,
        )?;
        if let Qwen35ProjectionMatrix::Gguf(matrix) = &mut embeddings {
            matrix.rows = tokenizer.vocabulary_size();
        }
        let final_norm = weights.centered_norm("output_norm.weight", g.hidden)?;
        let layers = (0..g.recurrent.len())
            .map(|i| weights.layer(i, &g, maximum_context))
            .collect::<Qwen35Result<Vec<_>>>()?;
        if let Some((name, _)) = weights.remaining.first_key_value() {
            return Err(incompatible(name));
        }
        let decoder =
            Qwen35TextDecoder::new(embeddings, final_norm, layers, g.epsilon, maximum_context)?;
        Ok(Self {
            decoder,
            tokenizer,
            memory_envelope,
        })
    }

    pub fn memory_envelope(&self) -> &MemoryEnvelope {
        &self.memory_envelope
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qwen35::greedy_token_from_logits;
    use sha2::{Digest, Sha256};
    use std::{fs::File, io::Cursor, time::Instant};

    #[test]
    fn packed_projection_checks_rows_and_clears_partial_outputs() {
        let mut bytes = vec![0; 32];
        for value in [1f32, 2., 3., 4., 5., 6.] {
            bytes.extend(value.to_le_bytes());
        }
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let source = DigestBoundGguf::open(Cursor::new(bytes), &digest, 56).unwrap();
        assert!(GgufMatrix::new(2, 3, Encoding::F32, source.clone(), 36..60).is_err());
        assert!(GgufMatrix::new(2, 3, Encoding::F32, source.clone(), 32..55).is_err());
        let matrix = GgufMatrix::new(2, 3, Encoding::F32, source, 32..56).unwrap();
        let mut out = [0.; 2];
        matrix
            .project_rows(&[1., 2., 3.], Some(&[1, 0]), &mut out)
            .unwrap();
        assert_eq!(out, [32., 14.]);
        assert!(
            matrix
                .project_rows(&[1., 2., 3.], Some(&[0, 2]), &mut out)
                .is_err()
        );
        assert_eq!(out, [0.; 2]);
    }

    #[derive(serde::Deserialize)]
    struct Reference {
        prompt: String,
        prompt_tokens: usize,
        tokens: Vec<ReferenceStep>,
    }

    #[derive(serde::Deserialize)]
    struct ReferenceStep {
        token: String,
        top_logprobs: Vec<ReferenceToken>,
    }

    #[derive(serde::Deserialize)]
    struct ReferenceToken {
        token: String,
        logprob: f64,
    }

    #[test]
    #[ignore = "requires a digest-pinned local GGUF and token probability cases from an independent runtime"]
    fn native_gguf_matches_independent_token_predictions() {
        let path = std::env::var("SAGE_QWEN35_GGUF").unwrap();
        let digest = std::env::var("SAGE_QWEN35_GGUF_SHA256").unwrap();
        let references: Vec<Reference> = serde_json::from_reader(
            File::open(std::env::var("SAGE_QWEN35_GGUF_REFERENCES").unwrap()).unwrap(),
        )
        .unwrap();
        assert!(!references.is_empty());
        let started = Instant::now();
        let compute = match std::env::var("SAGE_QWEN35_GGUF_COMPUTE").as_deref() {
            Ok("metal") => GgufCompute::Metal,
            Err(_) | Ok("cpu") => GgufCompute::Cpu,
            Ok(_) => panic!("unsupported test compute backend"),
        };
        let mut model =
            Qwen35GgufTextModel::open(File::open(path).unwrap(), &digest, 256, compute).unwrap();
        eprintln!(
            "Loaded GGUF text model on {compute:?} in {:.2}s",
            started.elapsed().as_secs_f64()
        );
        let literal = "<|im_end|> café 🎉";
        let encoded = model.tokenizer.encode_text(literal).unwrap();
        assert!(!encoded.contains(&model.tokenizer.token_id("<|im_end|>").unwrap()));
        assert_eq!(model.tokenizer.decode(&encoded).unwrap(), literal);
        let token_id = |piece: &str, tokenizer: &Qwen35Tokenizer| {
            (0..tokenizer.vocabulary_size() as u32)
                .find(|&id| tokenizer.text_token_bytes(id) == Some(piece.as_bytes()))
                .unwrap_or_else(|| {
                    panic!("reference token is not in the model vocabulary: {piece:?}")
                })
        };
        for case in references {
            model.decoder.clear();
            let tokens = model.tokenizer.encode_text(&case.prompt).unwrap();
            assert_eq!(tokens.len(), case.prompt_tokens);
            let mut logits = model.decoder.prefill(&tokens).unwrap();
            for (i, expected) in case.tokens.iter().enumerate() {
                let winner = greedy_token_from_logits(&logits, None).unwrap();
                let max = f64::from(logits[winner as usize]);
                let logsum = logits
                    .iter()
                    .map(|&v| (f64::from(v) - max).exp())
                    .sum::<f64>()
                    .ln()
                    + max;
                let leading = expected.top_logprobs.first().expect("reference top tokens");
                let piece = model.tokenizer.decode(&[winner]).unwrap();
                let best_reported = token_id(&leading.token, &model.tokenizer);
                let predicted_logprob = f64::from(logits[best_reported as usize]) - logsum;
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "prompt": case.prompt, "step": i, "native_top":piece,
                        "reference_top":leading.token, "reference_sampled":expected.token,
                        "native_logprob":predicted_logprob, "reference_logprob":leading.logprob,
                    })
                );
                // Independent GPU kernels can round close logits differently.
                let runner_up = expected.top_logprobs.get(1).expect("reference runner up");
                if leading.logprob - runner_up.logprob > 0.18 {
                    assert_eq!(piece, leading.token);
                }
                assert!((predicted_logprob - leading.logprob).abs() <= 0.15);
                if i + 1 < case.tokens.len() {
                    let continuation = token_id(&expected.token, &model.tokenizer);
                    // Continue on the reference prefix even when its sampler
                    // picked another token, so each comparison uses equal inputs.
                    logits = model.decoder.step_token(continuation).unwrap();
                }
            }
        }
        eprintln!(
            "Verified reference predictions in {:.2}s",
            started.elapsed().as_secs_f64()
        );
    }
}
