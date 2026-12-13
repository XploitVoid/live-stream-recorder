// native/tlr-stream-proxy/src/framing.rs — In-place / zero-copy WebM & fMP4 segment slicer for YouTube 2K/4K pump.

use bytes::Bytes;
use memchr::memmem;

const WEBM_SEGMENT_ID: [u8; 4] = [0x18, 0x53, 0x80, 0x67];
const WEBM_CLUSTER_ID: [u8; 4] = [0x1F, 0x43, 0xB6, 0x75];

/// Matches `lib/youtube-live-pump.js:prepareWebmSegment(buf, isFirst)` without extra copies.
pub fn prepare_webm_segment(mut buf: Vec<u8>, is_first: bool) -> Bytes {
    if buf.is_empty() {
        return Bytes::new();
    }
    if is_first {
        if let Some(idx) = memmem::find(&buf, &WEBM_SEGMENT_ID) {
            if idx + 5 <= buf.len() {
                let first_byte = buf[idx + 4];
                let mut vint_len = 1usize;
                let mut mask: u8 = 0x80;
                while vint_len <= 8 && (first_byte & mask) == 0 {
                    vint_len += 1;
                    mask >>= 1;
                }
                if vint_len <= 8 && idx + 4 + vint_len <= buf.len() {
                    buf[idx + 4] = mask | (mask - 1);
                    for k in 1..vint_len {
                        buf[idx + 4 + k] = 0xFF;
                    }
                }
            }
        }
        return Bytes::from(buf);
    }

    if let Some(c_idx) = memmem::find(&buf, &WEBM_CLUSTER_ID) {
        return Bytes::from(buf).slice(c_idx..);
    }
    Bytes::from(buf)
}

/// Matches `lib/youtube-live-pump.js:prepareMp4Segment(buf, isFirst)` with zero-copy `Bytes::slice`.
pub fn prepare_mp4_segment(buf: Vec<u8>, is_first: bool) -> Bytes {
    if buf.is_empty() || is_first {
        return Bytes::from(buf);
    }
    let mut off = 0usize;
    let len = buf.len();
    while off + 8 <= len {
        let mut size = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as u64;
        if &buf[off + 4..off + 8] == b"moof" {
            return Bytes::from(buf).slice(off..);
        }
        if size == 1 && off + 16 <= len {
            size = u64::from_be_bytes([
                buf[off + 8],
                buf[off + 9],
                buf[off + 10],
                buf[off + 11],
                buf[off + 12],
                buf[off + 13],
                buf[off + 14],
                buf[off + 15],
            ]);
        } else if size == 0 {
            break;
        }
        if size < 8 {
            break;
        }
        match (off as u64).checked_add(size) {
            Some(next) if next <= len as u64 => off = next as usize,
            _ => break,
        }
    }
    Bytes::from(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webm_first_patches_vint_and_next_slices_cluster() {
        let webm = vec![
            0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00, 0x00, 0x00, // EBML header stub
            0x18, 0x53, 0x80, 0x67, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x34, // 8-byte Segment VINT
            0x1F, 0x43, 0xB6, 0x75, 0xAA, 0xBB, // Cluster
        ];
        let first = prepare_webm_segment(webm.clone(), true);
        assert_eq!(&first[12..20], &[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

        let next = prepare_webm_segment(webm, false);
        assert_eq!(&next[..], &[0x1F, 0x43, 0xB6, 0x75, 0xAA, 0xBB]);
    }

    #[test]
    fn mp4_next_slices_from_moof() {
        let mut mp4 = Vec::new();
        // ftyp box (8 bytes)
        mp4.extend_from_slice(&8u32.to_be_bytes());
        mp4.extend_from_slice(b"ftyp");
        // sidx box (16 bytes with 64-bit extended size)
        mp4.extend_from_slice(&1u32.to_be_bytes());
        mp4.extend_from_slice(b"sidx");
        mp4.extend_from_slice(&16u64.to_be_bytes());
        // moof box (12 bytes)
        mp4.extend_from_slice(&12u32.to_be_bytes());
        mp4.extend_from_slice(b"moof");
        mp4.extend_from_slice(&[1, 2, 3, 4]);

        let first = prepare_mp4_segment(mp4.clone(), true);
        assert_eq!(first.len(), 36);

        let next = prepare_mp4_segment(mp4, false);
        assert_eq!(next.len(), 12);
        assert_eq!(&next[4..8], b"moof");
    }
}
