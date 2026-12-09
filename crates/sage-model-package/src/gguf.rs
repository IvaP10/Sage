//! Checked little-endian GGUF v3 tensor and metadata access. The index never
//! allocates model weights or interprets metadata strings as paths or code.
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{self, BufReader, Read, Seek, SeekFrom},
    ops::Range,
    sync::Arc,
};

const MAX_FILE: u64 = 16 * 1024 * 1024 * 1024;
const MAX_HEADER: u64 = 64 * 1024 * 1024;
const MAX_STRING: u64 = 1024 * 1024;
const MAX_ARRAY: u64 = 1_000_000;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

const VERIFY_BLOCK_BYTES: usize = 1024 * 1024;

#[cfg(target_os = "macos")]
type Snapshot = crate::weight_snapshot::WeightSnapshot;
#[cfg(not(target_os = "macos"))]
type Snapshot = Vec<u8>;

/// The exact bytes named by a trusted digest. On macOS the snapshot is backed
/// by an unlinked read-only mapping. Changes to the original file cannot
/// alter a loaded model.
pub struct DigestBoundGguf(Snapshot);

pub type GgufCursor = std::io::Cursor<GgufBytes>;

pub struct GgufBytes(Arc<DigestBoundGguf>);

impl AsRef<[u8]> for GgufBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref().as_ref()
    }
}

impl AsRef<[u8]> for DigestBoundGguf {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl DigestBoundGguf {
    pub fn open<R: Read + Seek>(
        mut source: R,
        expected: &str,
        maximum_bytes: u64,
    ) -> io::Result<Arc<Self>> {
        if !crate::valid_digest(expected) || expected.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(invalid("Invalid expected GGUF SHA-256."));
        }
        let length = source.seek(SeekFrom::End(0))?;
        if !(24..=maximum_bytes.min(MAX_FILE)).contains(&length) {
            return Err(invalid("GGUF size exceeds its admission limit."));
        }
        let length =
            usize::try_from(length).map_err(|_| invalid("GGUF size exceeds address space."))?;
        source.seek(SeekFrom::Start(0))?;

        #[cfg(target_os = "macos")]
        let mut output = tempfile::tempfile()?;
        #[cfg(not(target_os = "macos"))]
        let mut output = Vec::new();
        #[cfg(not(target_os = "macos"))]
        output
            .try_reserve_exact(length)
            .map_err(|_| io::Error::other("Cannot reserve GGUF weight memory."))?;

        use std::io::Write;
        let mut whole = Sha256::new();
        let mut buffer = vec![0; length.min(VERIFY_BLOCK_BYTES)];
        let mut remaining = length;
        while remaining != 0 {
            let count = remaining.min(VERIFY_BLOCK_BYTES);
            let block = &mut buffer[..count];
            source.read_exact(block)?;
            whole.update(&*block);
            output.write_all(block)?;
            remaining -= count;
        }
        if source.read(&mut [0])? != 0 || format!("{:x}", whole.finalize()) != expected {
            return Err(invalid("GGUF bytes differ from their expected SHA-256."));
        }
        #[cfg(target_os = "macos")]
        let output = Snapshot::new(output, length)?;
        Ok(Arc::new(Self(output)))
    }

    pub fn byte_length(&self) -> u64 {
        self.as_ref().len() as u64
    }

    pub fn reader(self: &Arc<Self>) -> GgufCursor {
        std::io::Cursor::new(GgufBytes(self.clone()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Encoding {
    F32,
    F16,
    Bf16,
    Q4K,
    Q6K,
}

impl Encoding {
    fn parse(value: u32) -> io::Result<Self> {
        match value {
            0 => Ok(Self::F32),
            1 => Ok(Self::F16),
            12 => Ok(Self::Q4K),
            14 => Ok(Self::Q6K),
            30 => Ok(Self::Bf16),
            _ => Err(invalid("Unsupported GGUF tensor encoding.")),
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::F32 => "F32",
            Self::F16 => "F16",
            Self::Bf16 => "BF16",
            Self::Q4K => "Q4_K",
            Self::Q6K => "Q6_K",
        }
    }
    fn block(self) -> (u64, u64) {
        match self {
            Self::F32 => (1, 4),
            Self::F16 | Self::Bf16 => (1, 2),
            Self::Q4K => (256, 144),
            Self::Q6K => (256, 210),
        }
    }
    pub fn row_bytes(self, columns: u64) -> io::Result<u64> {
        let (elements, bytes) = self.block();
        if columns == 0 || !columns.is_multiple_of(elements) {
            return Err(invalid("GGUF row does not contain whole weight blocks."));
        }
        (columns / elements)
            .checked_mul(bytes)
            .ok_or_else(|| invalid("GGUF row size overflow."))
    }
}

#[derive(Debug, Clone)]
pub struct Tensor {
    /// GGUF dimension zero is the contiguous row width.
    pub dimensions: Vec<u64>,
    pub encoding: Encoding,
    pub data: Range<u64>,
}

#[derive(Debug, Clone)]
pub enum Metadata {
    Unsigned(u64),
    Signed(i64),
    Float(f64),
    Boolean(bool),
    Text(String),
    // The byte range starts after the element type and count. Array contents
    // stay in the file until a caller requests that precise metadata key.
    Array {
        element_type: u32,
        count: u64,
        data: Range<u64>,
    },
}

struct Header<'a, R: Read + Seek> {
    reader: &'a mut BufReader<R>,
    position: u64,
    limit: u64,
}
impl<R: Read + Seek> Header<'_, R> {
    fn reserve(&mut self, n: u64) -> io::Result<()> {
        self.position = self
            .position
            .checked_add(n)
            .filter(|&end| end <= self.limit)
            .ok_or_else(|| invalid("Truncated or oversized GGUF header."))?;
        Ok(())
    }
    fn bytes<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        self.reserve(N as u64)?;
        let mut bytes = [0; N];
        self.reader.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }
    fn skip(&mut self, n: u64) -> io::Result<()> {
        self.reserve(n)?;
        self.reader
            .seek_relative(i64::try_from(n).map_err(|_| invalid("Invalid GGUF length."))?)
    }
    fn string(&mut self, max: u64) -> io::Result<String> {
        let n = self.u64()?;
        if n > max {
            return Err(invalid("GGUF string is too large."));
        }
        self.reserve(n)?;
        let mut value = vec![0; n as usize];
        self.reader.read_exact(&mut value)?;
        String::from_utf8(value).map_err(|_| invalid("Invalid UTF-8 in GGUF metadata."))
    }
    fn name(&mut self) -> io::Result<String> {
        let name = self.string(1024)?;
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err(invalid("Invalid GGUF name."));
        }
        Ok(name)
    }
    fn value(&mut self, kind: u32) -> io::Result<Metadata> {
        Ok(match kind {
            0 => Metadata::Unsigned(u8::from_le_bytes(self.bytes()?) as u64),
            1 => Metadata::Signed(i8::from_le_bytes(self.bytes()?) as i64),
            2 => Metadata::Unsigned(u16::from_le_bytes(self.bytes()?) as u64),
            3 => Metadata::Signed(i16::from_le_bytes(self.bytes()?) as i64),
            4 => Metadata::Unsigned(self.u32()? as u64),
            5 => Metadata::Signed(i32::from_le_bytes(self.bytes()?) as i64),
            6 => Metadata::Float(f32::from_le_bytes(self.bytes()?) as f64),
            7 => Metadata::Boolean(match self.bytes::<1>()?[0] {
                0 => false,
                1 => true,
                _ => return Err(invalid("Invalid GGUF boolean.")),
            }),
            8 => Metadata::Text(self.string(MAX_STRING)?),
            9 => {
                let element_type = self.u32()?;
                let count = self.u64()?;
                if count > MAX_ARRAY {
                    return Err(invalid("Oversized GGUF metadata array."));
                }
                let start = self.position;
                if element_type == 8 {
                    for _ in 0..count {
                        let len = self.u64()?;
                        if len > MAX_STRING {
                            return Err(invalid("Oversized GGUF string array element."));
                        }
                        self.skip(len)?;
                    }
                } else {
                    let width = match element_type {
                        0 | 1 | 7 => 1,
                        2 | 3 => 2,
                        4..=6 => 4,
                        10..=12 => 8,
                        _ => return Err(invalid("Unsupported GGUF array element type.")),
                    };
                    self.skip(count * width)?;
                }
                Metadata::Array {
                    element_type,
                    count,
                    data: start..self.position,
                }
            }
            10 => Metadata::Unsigned(self.u64()?),
            11 => Metadata::Signed(i64::from_le_bytes(self.bytes()?)),
            12 => Metadata::Float(f64::from_le_bytes(self.bytes()?)),
            _ => return Err(invalid("Unknown GGUF metadata type.")),
        })
    }
}

pub struct GgufReader<R: Read + Seek> {
    source: BufReader<R>,
    metadata: BTreeMap<String, Metadata>,
    tensors: BTreeMap<String, Tensor>,
}

impl<R: Read + Seek> GgufReader<R> {
    pub fn new(mut source: R) -> io::Result<Self> {
        let size = source.seek(SeekFrom::End(0))?;
        if !(24..=MAX_FILE).contains(&size) {
            return Err(invalid("GGUF file size is outside the supported limits."));
        }
        source.seek(SeekFrom::Start(0))?;
        let mut source = BufReader::with_capacity(64 * 1024, source);
        let mut header = Header {
            reader: &mut source,
            position: 0,
            limit: size.min(MAX_HEADER),
        };
        if &header.bytes::<4>()? != b"GGUF" || header.u32()? != 3 {
            return Err(invalid("Expected a little-endian GGUF v3 file."));
        }
        let tensor_count = header.u64()?;
        let field_count = header.u64()?;
        if !(1..=8192).contains(&tensor_count) || field_count > 4096 {
            return Err(invalid("Unreasonable GGUF table sizes."));
        }
        let mut metadata = BTreeMap::new();
        for _ in 0..field_count {
            let key = header.name()?;
            let kind = header.u32()?;
            let value = header.value(kind)?;
            if metadata.insert(key, value).is_some() {
                return Err(invalid("Duplicate GGUF metadata key."));
            }
        }
        let alignment = match metadata.get("general.alignment") {
            None => 32,
            Some(Metadata::Unsigned(n)) if n.is_power_of_two() && (1..=4096).contains(n) => *n,
            _ => return Err(invalid("Invalid GGUF tensor alignment.")),
        };
        let mut tensors = BTreeMap::new();
        for _ in 0..tensor_count {
            let name = header.name()?;
            let rank = header.u32()?;
            if !(1..=4).contains(&rank) {
                return Err(invalid("Unsupported GGUF tensor rank."));
            }
            let mut dimensions = Vec::with_capacity(rank as usize);
            for _ in 0..rank {
                let dim = header.u64()?;
                if dim == 0 || dim > 1 << 30 {
                    return Err(invalid("Invalid GGUF dimension."));
                }
                dimensions.push(dim);
            }
            let encoding = Encoding::parse(header.u32()?)?;
            let start = header.u64()?;
            let length =
                dimensions[1..]
                    .iter()
                    .try_fold(encoding.row_bytes(dimensions[0])?, |n, d| {
                        n.checked_mul(*d)
                            .ok_or_else(|| invalid("GGUF tensor size overflow."))
                    })?;
            let end = start
                .checked_add(length)
                .filter(|&n| n <= size)
                .ok_or_else(|| invalid("GGUF tensor extends beyond the file."))?;
            if !start.is_multiple_of(alignment) {
                return Err(invalid("Unaligned GGUF tensor offset."));
            }
            if tensors
                .insert(
                    name,
                    Tensor {
                        dimensions,
                        encoding,
                        data: start..end,
                    },
                )
                .is_some()
            {
                return Err(invalid("Duplicate GGUF tensor name."));
            }
        }
        let data_start = header.position.next_multiple_of(alignment);
        let mut spans = Vec::with_capacity(tensors.len());
        for tensor in tensors.values_mut() {
            tensor.data.start += data_start;
            tensor.data.end += data_start;
            if tensor.data.end > size {
                return Err(invalid("GGUF tensor data is truncated."));
            }
            spans.push(tensor.data.clone());
        }
        spans.sort_unstable_by_key(|span| span.start);
        if spans.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return Err(invalid("Overlapping GGUF tensor data."));
        }
        Ok(Self {
            source,
            metadata,
            tensors,
        })
    }
    pub fn tensors(&self) -> &BTreeMap<String, Tensor> {
        &self.tensors
    }
    pub fn metadata(&self) -> &BTreeMap<String, Metadata> {
        &self.metadata
    }
    pub fn read_array(&mut self, key: &str) -> io::Result<Vec<Metadata>> {
        let Some(Metadata::Array {
            element_type,
            count,
            data,
        }) = self.metadata.get(key)
        else {
            return Err(invalid("Missing GGUF metadata array."));
        };
        self.source.seek(SeekFrom::Start(data.start))?;
        let mut header = Header {
            reader: &mut self.source,
            position: data.start,
            limit: data.end,
        };
        let values = (0..*count)
            .map(|_| header.value(*element_type))
            .collect::<io::Result<Vec<_>>>()?;
        if header.position != data.end {
            return Err(invalid("GGUF array length changed."));
        }
        Ok(values)
    }
    pub fn read_row(&mut self, name: &str, row: u64) -> io::Result<Vec<f32>> {
        let tensor = self
            .tensors
            .get(name)
            .ok_or_else(|| invalid("Missing GGUF tensor."))?;
        let columns = tensor.dimensions[0];
        if columns > 1 << 20 {
            return Err(invalid("GGUF row exceeds the decode budget."));
        }
        let bytes = tensor.encoding.row_bytes(columns)?;
        let start = row
            .checked_mul(bytes)
            .and_then(|offset| tensor.data.start.checked_add(offset))
            .filter(|&s| s <= tensor.data.end - bytes)
            .ok_or_else(|| invalid("GGUF tensor row is out of bounds."))?;
        self.source.seek(SeekFrom::Start(start))?;
        let mut packed = vec![0; bytes as usize];
        self.source.read_exact(&mut packed)?;
        let mut values = vec![0.; columns as usize];
        decode_row(tensor.encoding, &packed, &mut values)?;
        Ok(values)
    }
}

pub fn decode_row(encoding: Encoding, bytes: &[u8], values: &mut [f32]) -> io::Result<()> {
    if bytes.len() as u64 != encoding.row_bytes(values.len() as u64)? {
        return Err(invalid("GGUF row input length differs from its shape."));
    }
    let (elems, stride) = encoding.block();
    for (packed, output) in bytes
        .chunks_exact(stride as usize)
        .zip(values.chunks_exact_mut(elems as usize))
    {
        match encoding {
            Encoding::F32 => output[0] = f32::from_le_bytes(packed.try_into().expect("four bytes")),
            Encoding::F16 => {
                output[0] = crate::f16_to_f32(u16::from_le_bytes([packed[0], packed[1]]))
            }
            Encoding::Bf16 => {
                output[0] = crate::bf16_to_f32(u16::from_le_bytes([packed[0], packed[1]]))
            }
            Encoding::Q4K => {
                let d = crate::f16_to_f32(u16::from_le_bytes([packed[0], packed[1]]));
                let min = crate::f16_to_f32(u16::from_le_bytes([packed[2], packed[3]]));
                let scales = &packed[4..16];
                for (group, chunk) in output.as_chunks_mut::<32>().0.iter_mut().enumerate() {
                    let (factor, bias) = if group < 4 {
                        (scales[group] & 63, scales[group + 4] & 63)
                    } else {
                        (
                            (scales[group + 4] & 15) | ((scales[group - 4] >> 6) << 4),
                            (scales[group + 4] >> 4) | ((scales[group] >> 6) << 4),
                        )
                    };
                    let lower = 16 + (group / 2) * 32;
                    for (offset, value) in chunk.iter_mut().enumerate() {
                        let q = (packed[lower + offset] >> ((group % 2) * 4)) & 15;
                        *value = (d * f32::from(factor)) * f32::from(q) - min * f32::from(bias);
                    }
                }
            }
            Encoding::Q6K => {
                let d = crate::f16_to_f32(u16::from_le_bytes([packed[208], packed[209]]));
                for (index, value) in output.iter_mut().enumerate() {
                    let half = index / 128;
                    let group = (index % 128) / 32;
                    let lane = index % 32;
                    let low =
                        (packed[half * 64 + (group % 2) * 32 + lane] >> ((group / 2) * 4)) & 15;
                    let high = (packed[128 + half * 32 + lane] >> (group * 2)) & 3;
                    let q = i32::from(low | (high << 4)) - 32;
                    let scale = packed[192 + index / 16] as i8;
                    *value = (d * f32::from(scale)) * q as f32;
                }
            }
        }
    }
    if values.iter().any(|v| !v.is_finite()) {
        return Err(invalid("Non-finite value in GGUF tensor row."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn verified_snapshot_is_immutable_after_the_source_changes() {
        use std::io::Write;
        let bytes = vec![11u8; VERIFY_BLOCK_BYTES + 37];
        let digest = format!("{:x}", Sha256::digest(&bytes));
        assert!(
            DigestBoundGguf::open(
                Cursor::new(bytes.clone()),
                &"a".repeat(64),
                bytes.len() as u64
            )
            .is_err()
        );
        assert!(DigestBoundGguf::open(Cursor::new(bytes.clone()), &digest, 30).is_err());
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&bytes).unwrap();
        let source =
            DigestBoundGguf::open(file.try_clone().unwrap(), &digest, bytes.len() as u64).unwrap();
        let mut view = source.reader();
        let mut value = [0; 4];
        view.seek(SeekFrom::Start((VERIFY_BLOCK_BYTES - 2) as u64))
            .unwrap();
        view.read_exact(&mut value).unwrap();
        assert_eq!(value, [11; 4]);
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&[12]).unwrap();
        view.seek(SeekFrom::Start(0)).unwrap();
        view.read_exact(&mut value).unwrap();
        assert_eq!(value, [11; 4]);
        let mut fresh = source.reader();
        fresh.read_exact(&mut value).unwrap();
        assert_eq!(value, [11; 4]);
        view.seek(SeekFrom::End(-4)).unwrap();
        view.read_exact(&mut value).unwrap();
        assert_eq!(value, [11; 4]);
    }

    fn string(bytes: &mut Vec<u8>, name: &str) {
        bytes.extend_from_slice(&(name.len() as u64).to_le_bytes());
        bytes.extend_from_slice(name.as_bytes());
    }
    fn fixture(entries: &[(&str, u32, u64)], payload: &[u8]) -> Vec<u8> {
        let mut v = b"GGUF".to_vec();
        v.extend(3_u32.to_le_bytes());
        v.extend((entries.len() as u64).to_le_bytes());
        v.extend(1_u64.to_le_bytes());
        string(&mut v, "general.architecture");
        v.extend(8_u32.to_le_bytes());
        string(&mut v, "fixture");
        for (name, ty, offset) in entries {
            string(&mut v, name);
            v.extend(2_u32.to_le_bytes());
            v.extend(2_u64.to_le_bytes());
            v.extend(2_u64.to_le_bytes());
            v.extend(ty.to_le_bytes());
            v.extend(offset.to_le_bytes());
        }
        v.resize(v.len().next_multiple_of(32), 0);
        v.extend(payload);
        v
    }
    #[test]
    fn tensor_access_is_limited_to_validated_rows() {
        let data: Vec<_> = [1f32, -2., 3., 4.]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let mut reader = GgufReader::new(Cursor::new(fixture(&[("A", 0, 0)], &data))).unwrap();
        assert_eq!(reader.read_row("A", 1).unwrap(), [3., 4.]);
        assert!(reader.read_row("A", 2).is_err());
        assert!(reader.read_row("A", u64::MAX).is_err());
        for entries in [
            vec![("A", 0, 1)],
            vec![("A", 12, 0)],
            vec![("A", 0, 0), ("B", 0, 0)],
            vec![("A", 0, 0), ("A", 0, 32)],
            vec![("A", 0, u64::MAX)],
        ] {
            assert!(GgufReader::new(Cursor::new(fixture(&entries, &[0; 64]))).is_err());
        }
        assert!(GgufReader::new(Cursor::new(fixture(&[("A", 0, 0)], &data[..12]))).is_err());
        assert!(decode_row(Encoding::F32, &f32::NAN.to_le_bytes(), &mut [0.]).is_err());
    }
}
