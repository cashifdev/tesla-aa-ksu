//! Minimal, allocation-light Annex-B H.264 NAL unit inspector used for caching
//! SPS/PPS parameter sets and detecting IDR keyframes.
//!
//! Design notes:
//! - Only NAL headers are inspected; slice payloads are never parsed or copied.
//! - Emulation prevention (`00 00 03`) guarantees that a start code can never appear
//!   inside a NAL payload, so a raw byte scan for `00 00 01` is spec-correct.
//! - Every index is bounds-checked; truncated / garbage input can never panic.

/// Metadata extracted from one Annex-B access unit.
#[derive(Debug, Default)]
pub struct H264Info {
    pub has_sps: bool,
    pub has_pps: bool,
    pub is_idr: bool,
    pub has_vcl: bool,
    /// All SPS NAL units of this buffer, each prefixed with a normalized 4-byte start code.
    pub sps_nal: Option<Vec<u8>>,
    /// All PPS NAL units of this buffer, each prefixed with a normalized 4-byte start code.
    pub pps_nal: Option<Vec<u8>>,
}

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Find the next Annex-B start code at or after `from`.
/// Returns `(start_code_pos, nal_payload_pos)`.
///
/// Uses the classic "skip 3" scan: if `data[i] > 1`, none of `i`, `i+1`, `i+2` can be
/// the trailing `01` byte of a start code, so the scan advances by 3 bytes at once.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let len = data.len();
    let mut i = from.checked_add(2)?;
    while i < len {
        let b = data[i];
        if b > 1 {
            i += 3;
            continue;
        }
        if b == 1 && data[i - 1] == 0 && data[i - 2] == 0 {
            let sc = if i >= from + 3 && data[i - 3] == 0 { i - 3 } else { i - 2 };
            return Some((sc, i + 1));
        }
        i += 1;
    }
    None
}

/// Iterate over every NAL unit payload `(nal_start, nal_end)` (start code excluded,
/// trailing_zero_8bits trimmed). Empty NAL units are skipped.
pub fn for_each_nal(data: &[u8], mut f: impl FnMut(usize, usize)) {
    let mut next = find_start_code(data, 0);
    while let Some((_, nal_start)) = next {
        let following = find_start_code(data, nal_start);
        let mut nal_end = following.map(|(sc, _)| sc).unwrap_or(data.len());
        // A valid NAL never ends with 0x00 (rbsp_stop_bit / cabac_zero_word 0x03 rule),
        // so any trailing zeros belong to trailing_zero_8bits padding.
        while nal_end > nal_start && data[nal_end - 1] == 0 {
            nal_end -= 1;
        }
        if nal_start < nal_end {
            f(nal_start, nal_end);
        }
        next = following;
    }
}

fn append_nal(dst: &mut Option<Vec<u8>>, nal: &[u8]) {
    let buf = dst.get_or_insert_with(|| Vec::with_capacity(nal.len() + 4));
    buf.extend_from_slice(&START_CODE);
    buf.extend_from_slice(nal);
}

/// Inspect an Annex-B buffer and classify its NAL units.
pub fn inspect_annexb(data: &[u8]) -> H264Info {
    let mut info = H264Info::default();
    for_each_nal(data, |start, end| {
        let header = data[start];
        // forbidden_zero_bit must be 0; a set bit means a corrupted NAL -> ignore it.
        if header & 0x80 != 0 {
            return;
        }
        match header & 0x1F {
            7 => {
                info.has_sps = true;
                append_nal(&mut info.sps_nal, &data[start..end]);
            }
            8 => {
                info.has_pps = true;
                append_nal(&mut info.pps_nal, &data[start..end]);
            }
            5 => {
                info.is_idr = true;
                info.has_vcl = true;
            }
            1..=4 => info.has_vcl = true,
            _ => {}
        }
    });
    info
}

/// Combine cached SPS + PPS into a single Annex-B config packet.
pub fn combine_sps_pps(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sps.len() + pps.len());
    out.extend_from_slice(sps);
    out.extend_from_slice(pps);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x42, 0xE0, 0x28, 0xDA];
    const PPS: &[u8] = &[0x68, 0xCE, 0x3C, 0x80];
    const PPS2: &[u8] = &[0x68, 0xCE, 0x06, 0xE2];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x03, 0x01, 0x7F];
    const P: &[u8] = &[0x41, 0x9A, 0x22, 0x10];

    fn au(parts: &[(&[u8], bool)]) -> Vec<u8> {
        let mut v = Vec::new();
        for (nal, four) in parts {
            if *four {
                v.extend_from_slice(&[0, 0, 0, 1]);
            } else {
                v.extend_from_slice(&[0, 0, 1]);
            }
            v.extend_from_slice(nal);
        }
        v
    }

    fn with_sc(nal: &[u8]) -> Vec<u8> {
        let mut v = START_CODE.to_vec();
        v.extend_from_slice(nal);
        v
    }

    #[test]
    fn detects_idr_with_params_and_mixed_start_codes() {
        let data = au(&[(SPS, true), (PPS, false), (IDR, true)]);
        let info = inspect_annexb(&data);
        assert!(info.has_sps && info.has_pps && info.is_idr && info.has_vcl);
        assert_eq!(info.sps_nal.unwrap(), with_sc(SPS));
        // 3-byte start code is normalized to 4 bytes
        assert_eq!(info.pps_nal.unwrap(), with_sc(PPS));
    }

    #[test]
    fn collects_multiple_pps() {
        let data = au(&[(SPS, true), (PPS, true), (PPS2, true), (IDR, true)]);
        let info = inspect_annexb(&data);
        let mut expect = with_sc(PPS);
        expect.extend_from_slice(&with_sc(PPS2));
        assert_eq!(info.pps_nal.unwrap(), expect);
    }

    #[test]
    fn delta_frame_is_vcl_not_idr() {
        let info = inspect_annexb(&au(&[(P, true)]));
        assert!(info.has_vcl && !info.is_idr && !info.has_sps);
    }

    #[test]
    fn trims_trailing_zero_padding() {
        let mut data = au(&[(SPS, true)]);
        data.extend_from_slice(&[0, 0]); // trailing_zero_8bits
        data.extend_from_slice(&au(&[(PPS, true)]));
        let info = inspect_annexb(&data);
        assert_eq!(info.sps_nal.unwrap(), with_sc(SPS));
    }

    #[test]
    fn rejects_forbidden_bit() {
        let info = inspect_annexb(&au(&[(&[0xE5, 0x11, 0x22], true)]));
        assert!(!info.is_idr && !info.has_vcl);
    }

    #[test]
    fn truncated_and_garbage_input_never_panics() {
        for data in [
            &[][..],
            &[0][..],
            &[0, 0][..],
            &[0, 0, 1][..],
            &[0, 0, 0, 1][..],
            &[0, 0, 0, 0, 0][..],
            &[1, 1, 1, 0, 0][..],
            &[0xFF; 17][..],
        ] {
            let info = inspect_annexb(data);
            assert!(!info.has_vcl);
        }
        // Pseudo-random fuzz
        let mut x: u32 = 0x1234_5678;
        for len in 0..512usize {
            let buf: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    (x % 4) as u8 // dense in 0/1 bytes to stress start-code paths
                })
                .collect();
            let _ = inspect_annexb(&buf);
        }
    }

    #[test]
    fn start_code_at_buffer_end_yields_no_nal() {
        let mut data = au(&[(P, true)]);
        data.extend_from_slice(&[0, 0, 1]);
        let mut n = 0;
        for_each_nal(&data, |_, _| n += 1);
        assert_eq!(n, 1);
    }
}
