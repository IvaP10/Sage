//! Import the Qwen3.5 2B vision tower and projector from checked GGUF bytes.

use std::{
    io::{Read, Seek},
    sync::Arc,
};

use sage_inference_math::CpuMatrix;
use sage_model_package::MAX_QWEN35_GGUF_PROJECTOR_BYTES;

use super::{
    DigestBoundGguf, Encoding, GgufCompute, GgufCursor, GgufReader, Metadata, MetalImport, Weights,
    incompatible,
};
use crate::{
    Qwen35Result,
    qwen35_vision::{
        Qwen35PatchEmbed, Qwen35RgbImage, Qwen35VisionBlock, Qwen35VisionBlockStack,
        Qwen35VisionBlockWeights, Qwen35VisionEncoder, Qwen35VisionEncoding,
        Qwen35VisionPatchMerger, Qwen35VisionPatchMergerWeights, Qwen35VisionPositionEmbedding,
        Qwen35VisionProcessor,
    },
};

/// One image within the 24-layer attention work bound of the current runtime.
pub const MAX_IMAGE_TOKENS: usize = 64;

const CHANNELS: usize = 3;
const PATCH: usize = 16;
const MERGE: usize = 2;
const BLOCKS: usize = 24;
const HEADS: usize = 16;
const VISION_WIDTH: usize = 1024;
const INTERMEDIATE: usize = 4096;
pub const TEXT_WIDTH: usize = 2048;
const POSITION_COUNT: usize = 2304;

pub struct Qwen35GgufVision {
    encoder: Qwen35VisionEncoder,
}

pub struct EncodedGgufImage {
    /// Merged rows and columns in image token order.
    pub grid: (usize, usize),
    pub encoding: Qwen35VisionEncoding,
}

impl Qwen35GgufVision {
    /// This entry point requires an expected digest from the caller's model
    /// admission decision, independently of the source file's own metadata.
    pub fn open<R: Read + Seek>(
        source: R,
        expected_sha256: &str,
        compute: GgufCompute,
    ) -> Qwen35Result<Self> {
        let source =
            DigestBoundGguf::open(source, expected_sha256, MAX_QWEN35_GGUF_PROJECTOR_BYTES)?;
        Self::from_verified_weights(source, compute)
    }

    pub fn from_verified_weights(
        source: Arc<DigestBoundGguf>,
        compute: GgufCompute,
    ) -> Qwen35Result<Self> {
        if source.byte_length() > MAX_QWEN35_GGUF_PROJECTOR_BYTES {
            return Err(incompatible("vision projector file size"));
        }
        let mut index = GgufReader::new(source.reader())?;
        validate_geometry(&mut index)?;
        let metal = match compute {
            GgufCompute::Cpu => None,
            GgufCompute::Metal => Some(MetalImport::new(INTERMEDIATE, INTERMEDIATE)?),
        };
        let mut weights = Weights {
            remaining: index.tensors().clone(),
            reader: source.reader(),
            source,
            metal,
        };
        let dimensions = [PATCH, PATCH, CHANNELS, VISION_WIDTH];
        let first = weights.values("v.patch_embd.weight", &dimensions)?;
        let second = weights.values("v.patch_embd.weight.1", &dimensions)?;
        // GGUF stores the two temporal kernels separately. The prepared
        // still-image patch rows interleave them within each input channel.
        let channel_size = PATCH * PATCH;
        let mut patch_kernel = Vec::with_capacity(first.len() + second.len());
        for (first, second) in first
            .chunks_exact(channel_size)
            .zip(second.chunks_exact(channel_size))
        {
            patch_kernel.extend_from_slice(first);
            patch_kernel.extend_from_slice(second);
        }
        let patch = Qwen35PatchEmbed::new(
            CpuMatrix::new(VISION_WIDTH, CHANNELS * 2 * channel_size, patch_kernel)?.into(),
            weights.values("v.patch_embd.bias", &[VISION_WIDTH])?,
        )?;
        let position = Qwen35VisionPositionEmbedding::new(CpuMatrix::new(
            POSITION_COUNT,
            VISION_WIDTH,
            weights.values("v.position_embd.weight", &[VISION_WIDTH, POSITION_COUNT])?,
        )?)?;

        let mut blocks = Vec::with_capacity(BLOCKS);
        for layer in 0..BLOCKS {
            let name = |field: &str| format!("v.blk.{layer}.{field}");
            blocks.push(Qwen35VisionBlock::new(
                HEADS,
                Qwen35VisionBlockWeights {
                    norm1_weight: weights.values(&name("ln1.weight"), &[VISION_WIDTH])?,
                    norm1_bias: weights.values(&name("ln1.bias"), &[VISION_WIDTH])?,
                    qkv_projection: weights.packed_projection(
                        &name("attn_qkv.weight"),
                        VISION_WIDTH * 3,
                        VISION_WIDTH,
                        &[Encoding::Bf16],
                    )?,
                    qkv_bias: weights.values(&name("attn_qkv.bias"), &[VISION_WIDTH * 3])?,
                    attention_projection: weights.packed_projection(
                        &name("attn_out.weight"),
                        VISION_WIDTH,
                        VISION_WIDTH,
                        &[Encoding::Bf16],
                    )?,
                    attention_bias: weights.values(&name("attn_out.bias"), &[VISION_WIDTH])?,
                    norm2_weight: weights.values(&name("ln2.weight"), &[VISION_WIDTH])?,
                    norm2_bias: weights.values(&name("ln2.bias"), &[VISION_WIDTH])?,
                    mlp_input_projection: weights.packed_projection(
                        &name("ffn_up.weight"),
                        INTERMEDIATE,
                        VISION_WIDTH,
                        &[Encoding::Bf16],
                    )?,
                    mlp_input_bias: weights.values(&name("ffn_up.bias"), &[INTERMEDIATE])?,
                    mlp_output_projection: weights.packed_projection(
                        &name("ffn_down.weight"),
                        VISION_WIDTH,
                        INTERMEDIATE,
                        &[Encoding::Bf16],
                    )?,
                    mlp_output_bias: weights.values(&name("ffn_down.bias"), &[VISION_WIDTH])?,
                },
            )?);
        }
        let merger = Qwen35VisionPatchMerger::new(
            VISION_WIDTH,
            TEXT_WIDTH,
            Qwen35VisionPatchMergerWeights {
                norm_weight: weights.values("v.post_ln.weight", &[VISION_WIDTH])?,
                norm_bias: weights.values("v.post_ln.bias", &[VISION_WIDTH])?,
                input_projection: weights.packed_projection(
                    "mm.0.weight",
                    INTERMEDIATE,
                    VISION_WIDTH * MERGE * MERGE,
                    &[Encoding::Bf16],
                )?,
                input_bias: weights.values("mm.0.bias", &[INTERMEDIATE])?,
                output_projection: weights.packed_projection(
                    "mm.2.weight",
                    TEXT_WIDTH,
                    INTERMEDIATE,
                    &[Encoding::Bf16],
                )?,
                output_bias: weights.values("mm.2.bias", &[TEXT_WIDTH])?,
            },
        )?;
        if let Some((name, _)) = weights.remaining.first_key_value() {
            return Err(incompatible(name));
        }
        let encoder = Qwen35VisionEncoder::new(
            patch,
            position,
            Qwen35VisionBlockStack::new(blocks)?,
            merger,
        )?;
        Ok(Self { encoder })
    }

    pub fn encode_rgb(
        &self,
        image: Qwen35RgbImage<'_>,
        maximum_vision_tokens: usize,
    ) -> Qwen35Result<EncodedGgufImage> {
        let prepared = Qwen35VisionProcessor::prepare_rgb_pixels(
            image,
            maximum_vision_tokens.min(MAX_IMAGE_TOKENS),
        )?;
        let (rows, columns) = prepared.patch_grid();
        Ok(EncodedGgufImage {
            grid: (rows / MERGE, columns / MERGE),
            encoding: self.encoder.encode_prepared_image(&prepared)?,
        })
    }
}

fn validate_geometry(index: &mut GgufReader<GgufCursor>) -> Qwen35Result<()> {
    let fields = index.metadata();
    let text = [
        ("general.architecture", "clip"),
        ("general.type", "mmproj"),
        ("clip.projector_type", "qwen3vl_merger"),
    ];
    let numbers = [
        ("clip.vision.block_count", BLOCKS),
        ("clip.vision.attention.head_count", HEADS),
        ("clip.vision.image_size", 768),
        ("clip.vision.patch_size", PATCH),
        ("clip.vision.spatial_merge_size", MERGE),
        ("clip.vision.projection_dim", TEXT_WIDTH),
        ("clip.vision.embedding_length", VISION_WIDTH),
        ("clip.vision.feed_forward_length", INTERMEDIATE),
    ];
    let flags = ["clip.has_vision_encoder", "clip.use_gelu"];
    let normalization = ["clip.vision.image_mean", "clip.vision.image_std"];
    let epsilon = "clip.vision.attention.layer_norm_epsilon";
    let deepstack = "clip.vision.is_deepstack_layers";
    for (key, expected) in text {
        if !matches!(fields.get(key), Some(Metadata::Text(value)) if value == expected) {
            return Err(incompatible(key));
        }
    }
    for (key, expected) in numbers {
        if !matches!(fields.get(key), Some(Metadata::Unsigned(value)) if *value == expected as u64)
        {
            return Err(incompatible(key));
        }
    }
    for key in flags {
        if !matches!(fields.get(key), Some(Metadata::Boolean(true))) {
            return Err(incompatible(key));
        }
    }
    if !matches!(fields.get(epsilon), Some(Metadata::Float(value)) if *value == f64::from(1e-6_f32))
    {
        return Err(incompatible(epsilon));
    }
    for key in fields.keys().filter(|key| key.starts_with("clip.")) {
        if !text.iter().any(|(name, _)| name == key)
            && !numbers.iter().any(|(name, _)| name == key)
            && !flags.contains(&key.as_str())
            && !normalization.contains(&key.as_str())
            && key != epsilon
            && key != deepstack
        {
            return Err(incompatible(key));
        }
    }
    for key in normalization {
        if !matches!(
            index.metadata().get(key),
            Some(Metadata::Array {
                element_type: 6,
                count: 3,
                ..
            })
        ) || index
            .read_array(key)?
            .iter()
            .any(|value| !matches!(value, Metadata::Float(value) if *value == 0.5))
        {
            return Err(incompatible(key));
        }
    }
    if !matches!(index.metadata().get(deepstack), Some(Metadata::Array { element_type: 7, count, .. }) if *count == BLOCKS as u64)
        || index
            .read_array(deepstack)?
            .iter()
            .any(|value| !matches!(value, Metadata::Boolean(false)))
    {
        return Err(incompatible(deepstack));
    }
    Ok(())
}
