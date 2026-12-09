//! The path-free PDF merge exchange shared by Core and the document worker.

pub const BUILD_REQUEST: &[u8; 8] = b"SAGEPMQ1";
pub const BUILD_RESPONSE: &[u8; 8] = b"SAGEPMR1";
pub const VERIFY_REQUEST: &[u8; 8] = b"SAGEPVQ1";
pub const VERIFY_RESPONSE: &[u8; 8] = b"SAGEPVR1";
pub const MIN_DOCUMENTS: usize = 2;
pub const MAX_DOCUMENTS: usize = 32;
pub const MAX_SOURCE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_PAGES: usize = 256;

pub fn verified_page_count(counts: &[u32]) -> Option<u32> {
    if !(MIN_DOCUMENTS..=MAX_DOCUMENTS).contains(&counts.len()) {
        return None;
    }
    counts.iter().try_fold(0_u32, |total, &pages| {
        if pages == 0 || pages > MAX_PAGES as u32 - total {
            return None;
        }
        Some(total + pages)
    })
}
