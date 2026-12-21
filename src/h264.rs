//! Minimal Annex-B H.264 NAL unit inspector for caching SPS/PPS and detecting IDR keyframes.

/// Inspects an Annex-B H.264 buffer and extracts metadata without copying the full frame.
#[derive(Debug, Default)]
pub struct H264Info {
    pub has_sps: bool,
    pub has_pps: bool,
    pub is_idr: bool,
    pub has_vcl: bool,
    pub sps_nal: Option<Vec<u8>>,
    pub pps_nal: Option<Vec<u8>>,
}

/// Find start codes (0x000001 or 0x00000001) and inspect each NAL unit's type.
pub fn inspect_annexb(data: &[u8]) -> H264Info {
    let mut info = H264Info::default();
    let mut offsets: Vec<(usize, usize)> = Vec::new(); // (start_code_pos, nal_start_pos)

    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                offsets.push((i, i + 4));
                i += 4;
                continue;
            } else if data[i + 2] == 1 {
                offsets.push((i, i + 3));
                i += 3;
                continue;
            }
        }
        i += 1;
    }

    for idx in 0..offsets.len() {
        let (sc_start, nal_start) = offsets[idx];
        let nal_end = if idx + 1 < offsets.len() {
            offsets[idx + 1].0
        } else {
            data.len()
        };
        if nal_start >= nal_end {
            continue;
        }
        let nal_type = data[nal_start] & 0x1F;
        match nal_type {
            7 => {
                info.has_sps = true;
                info.sps_nal = Some(data[sc_start..nal_end].to_vec());
            }
            8 => {
                info.has_pps = true;
                info.pps_nal = Some(data[sc_start..nal_end].to_vec());
            }
            5 => {
                info.is_idr = true;
                info.has_vcl = true;
            }
            1..=4 => {
                info.has_vcl = true;
            }
            _ => {}
        }
    }

    info
}

/// Combine cached SPS + PPS into a single Annex-B config packet.
pub fn combine_sps_pps(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(sps.len() + pps.len());
    out.extend_from_slice(sps);
    out.extend_from_slice(pps);
    out
}
