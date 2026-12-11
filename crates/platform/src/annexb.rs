//! Conversión común Annex-B → AVCC/hvcC para los codificadores hardware Linux.

use crate::h264::{EncodedFrame, avc_config};

pub(crate) fn convert_h264_annexb(
    data: &[u8],
    packet_keyframe: bool,
    config_sent: &mut bool,
) -> Result<EncodedFrame, String> {
    let mut avcc = Vec::with_capacity(data.len());
    let mut sps = None;
    let mut pps = None;
    let mut keyframe = packet_keyframe;
    for nal in annexb_nals(data) {
        if nal.len() < 2 {
            continue;
        }
        match nal[0] & 0x1F {
            7 => sps = Some(nal.to_vec()),
            8 => pps = Some(nal.to_vec()),
            5 => {
                keyframe = true;
                push_length_nal(&mut avcc, nal);
            }
            _ => push_length_nal(&mut avcc, nal),
        }
    }
    let config = match (sps, pps, *config_sent) {
        (Some(sps), Some(pps), false) => {
            *config_sent = true;
            Some(avc_config(&sps, &pps))
        }
        _ => None,
    };
    Ok(EncodedFrame {
        avcc,
        keyframe,
        config,
    })
}

pub(crate) fn convert_hevc_annexb(
    data: &[u8],
    packet_keyframe: bool,
    config_sent: &mut bool,
) -> Result<EncodedFrame, String> {
    let mut hvcc_nals = Vec::with_capacity(data.len());
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    let mut keyframe = packet_keyframe;
    for nal in annexb_nals(data) {
        if nal.len() < 3 {
            continue;
        }
        match (nal[0] >> 1) & 0x3F {
            32 => vps = Some(nal.to_vec()),
            33 => sps = Some(nal.to_vec()),
            34 => pps = Some(nal.to_vec()),
            kind => {
                if (16..=23).contains(&kind) {
                    keyframe = true;
                }
                push_length_nal(&mut hvcc_nals, nal);
            }
        }
    }
    let config = match (vps, sps, pps, *config_sent) {
        (Some(vps), Some(sps), Some(pps), false) => {
            let config = hevc_config(&vps, &sps, &pps)?;
            *config_sent = true;
            Some(config)
        }
        _ => None,
    };
    Ok(EncodedFrame {
        avcc: hvcc_nals,
        keyframe,
        config,
    })
}

fn push_length_nal(out: &mut Vec<u8>, nal: &[u8]) {
    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
    out.extend_from_slice(nal);
}

fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if i + 4 <= data.len() && data[i..].starts_with(&[0, 0, 0, 1]) {
            starts.push((i, 4));
            i += 4;
        } else if data[i..].starts_with(&[0, 0, 1]) {
            starts.push((i, 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .filter_map(|(index, &(start, prefix))| {
            let payload = start + prefix;
            let end = starts
                .get(index + 1)
                .map(|(end, _)| *end)
                .unwrap_or(data.len());
            (payload < end).then_some(&data[payload..end])
        })
        .collect()
}

/// HEVCDecoderConfigurationRecord para entrada NV12/Main 8-bit. Los VPS/SPS/PPS
/// se incrustan completos; de la SPS sólo hacen falta los campos iniciales de
/// `profile_tier_level`, que van alineados a byte tras quitar emulation prevention.
fn hevc_config(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, String> {
    if sps.len() < 3 {
        return Err("SPS HEVC demasiado corto".into());
    }
    let rbsp = hevc_rbsp(&sps[2..]);
    if rbsp.len() < 13 {
        return Err("SPS HEVC sin profile_tier_level completo".into());
    }
    let temporal_layers = ((rbsp[0] >> 1) & 0x7) + 1;
    let temporal_nested = rbsp[0] & 1;
    let mut out = Vec::with_capacity(vps.len() + sps.len() + pps.len() + 40);
    out.push(1);
    out.push(rbsp[1]);
    out.extend_from_slice(&rbsp[2..6]);
    out.extend_from_slice(&rbsp[6..12]);
    out.push(rbsp[12]);
    out.extend_from_slice(&0xF000u16.to_be_bytes());
    out.push(0xFC);
    out.push(0xFC | 1);
    out.push(0xF8);
    out.push(0xF8);
    out.extend_from_slice(&0u16.to_be_bytes());
    out.push((temporal_layers << 3) | (temporal_nested << 2) | 3);
    out.push(3);
    for (kind, nal) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
        out.push(0x80 | kind);
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

fn hevc_rbsp(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0;
    for &byte in payload {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::annexb_nals;

    #[test]
    fn annexb_parser_uses_the_full_start_code_as_separator() {
        let stream = [0, 0, 0, 1, 7, 10, 0, 0, 0, 1, 8, 20, 0, 0, 1, 5, 30];
        let nals = annexb_nals(&stream);
        assert_eq!(nals, vec![&[7, 10][..], &[8, 20][..], &[5, 30][..]]);
    }
}
