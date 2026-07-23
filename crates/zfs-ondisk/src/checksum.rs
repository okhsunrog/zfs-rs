//! Block checksums: fletcher2, fletcher4, sha256.
//!
//! A checksum result is four u64 words (`zio_cksum_t` in OpenZFS). Fletcher
//! "native" variants read words in the writer's byte order; since we only
//! support little-endian-written pools for now, native means little-endian
//! here. Trailing bytes that don't fill a word are ignored, matching the C
//! implementations (buffers are always word-multiple in practice).

use sha2::{Digest, Sha256};

/// `zio_cksum_t`: four 64-bit words.
pub type ZioCksum = [u64; 4];

/// Fletcher-2: two interleaved 64-bit fletcher lanes over u64 words.
pub fn fletcher2(data: &[u8]) -> ZioCksum {
    let (mut a0, mut a1, mut b0, mut b1) = (0u64, 0u64, 0u64, 0u64);
    for pair in data.chunks_exact(16) {
        let x0 = u64::from_le_bytes(pair[0..8].try_into().unwrap());
        let x1 = u64::from_le_bytes(pair[8..16].try_into().unwrap());
        a0 = a0.wrapping_add(x0);
        a1 = a1.wrapping_add(x1);
        b0 = b0.wrapping_add(a0);
        b1 = b1.wrapping_add(a1);
    }
    [a0, a1, b0, b1]
}

/// Fletcher-4: running sums a/b/c/d over u32 words.
pub fn fletcher4(data: &[u8]) -> ZioCksum {
    let (mut a, mut b, mut c, mut d) = (0u64, 0u64, 0u64, 0u64);
    for word in data.chunks_exact(4) {
        let w = u32::from_le_bytes(word.try_into().unwrap()) as u64;
        a = a.wrapping_add(w);
        b = b.wrapping_add(a);
        c = c.wrapping_add(b);
        d = d.wrapping_add(c);
    }
    [a, b, c, d]
}

/// Self-checksumming (`ZEC`) tail: a magic plus a `ZioCksum`, at the end
/// of the block.
pub const ZEC_SIZE: usize = 40;
pub const ZEC_MAGIC: u64 = 0x0210da7ab10c7a11;

/// Result of verifying an embedded (ZEC) block checksum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZecStatus {
    Good,
    Bad,
    /// No ZEC magic present (slot never written).
    Missing,
}

/// Verify a ZEC-tailed block. Self-checksummed blocks (labels, uberblocks,
/// gang headers) store SHA-256 over the whole block computed *with* a
/// type-specific verifier temporarily written into the checksum slot;
/// re-inserting `verifier` and hashing must reproduce the stored value.
///
/// Verifiers: label = `[disk_offset, 0, 0, 0]`; gang header =
/// `[vdev, dva_offset, phys_birth, 0]`.
pub fn verify_zec(buf: &[u8], verifier: ZioCksum) -> crate::Result<ZecStatus> {
    use zfs_alloc::TrySlice;
    if buf.len() < ZEC_SIZE {
        return Ok(ZecStatus::Missing);
    }
    let eck_at = buf.len() - ZEC_SIZE;
    let magic = u64::from_le_bytes(buf[eck_at..eck_at + 8].try_into().unwrap());
    if magic != ZEC_MAGIC {
        return Ok(ZecStatus::Missing);
    }
    let mut expected: ZioCksum = [0; 4];
    for (i, word) in expected.iter_mut().enumerate() {
        let at = eck_at + 8 + i * 8;
        *word = u64::from_le_bytes(buf[at..at + 8].try_into().unwrap());
    }
    let mut work = buf.try_to_vec()?;
    for (i, w) in verifier.iter().enumerate() {
        let at = eck_at + 8 + i * 8;
        work[at..at + 8].copy_from_slice(&w.to_le_bytes());
    }
    Ok(if sha256(&work) == expected {
        ZecStatus::Good
    } else {
        ZecStatus::Bad
    })
}

/// SHA-256 folded into a `ZioCksum` the way `zio_checksum_SHA256` does:
/// each 8-byte chunk of the digest becomes one word, read big-endian.
pub fn sha256(data: &[u8]) -> ZioCksum {
    let digest = Sha256::digest(data);
    let mut out = [0u64; 4];
    for (word, chunk) in out.iter_mut().zip(digest.chunks_exact(8)) {
        *word = u64::from_be_bytes(chunk.try_into().unwrap());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hand-computed: fletcher4 over the u32 words [1, 2].
    #[test]
    fn fletcher4_two_words() {
        let mut buf = [0u8; 8];
        buf[0..4].copy_from_slice(&1u32.to_le_bytes());
        buf[4..8].copy_from_slice(&2u32.to_le_bytes());
        // a = 1+2 = 3; b = 1+3 = 4; c = 1+4 = 5; d = 1+5 = 6
        assert_eq!(fletcher4(&buf), [3, 4, 5, 6]);
    }

    #[test]
    fn fletcher2_two_pairs() {
        let mut buf = [0u8; 32];
        for (i, val) in [1u64, 2, 3, 4].iter().enumerate() {
            buf[i * 8..i * 8 + 8].copy_from_slice(&val.to_le_bytes());
        }
        // lane0 words: 1, 3 -> a0 = 4, b0 = 1 + 4 = 5
        // lane1 words: 2, 4 -> a1 = 6, b1 = 2 + 6 = 8
        assert_eq!(fletcher2(&buf), [4, 6, 5, 8]);
    }

    #[test]
    fn sha256_empty() {
        // SHA-256 of empty input, first 8 bytes big-endian: e3b0c44298fc1c14.
        assert_eq!(sha256(&[])[0], 0xe3b0c44298fc1c14);
    }
}
