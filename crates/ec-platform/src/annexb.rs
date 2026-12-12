//! AVCC (length-prefixed) to Annex B (start code) conversion for HEVC and H.264.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/vt_encoder.mm (`platf::vt::append_annexb`)
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! The CoreMedia calls stay in `macos::encode`; this file is the byte logic only, so
//! it is tested on every OS. Keyframes get the parameter sets (VPS, SPS, PPS for
//! HEVC) in front, each behind a four-byte start code, and the converter refuses
//! zero-length NAL units, lengths that overrun the buffer and trailing bytes.

pub(crate) const START_CODE: [u8; 4] = [0, 0, 0, 1];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AnnexBError {
    #[error("NAL length size {0} is not 1 to 4")]
    BadLengthSize(usize),
    #[error("empty parameter set")]
    EmptyParameterSet,
    #[error("NAL unit of length 0 at byte {0}")]
    ZeroLengthNal(usize),
    #[error("NAL unit at byte {offset} claims {len} bytes, only {left} left")]
    Overrun { offset: usize, len: u64, left: usize },
    #[error("{0} trailing bytes after the last NAL unit")]
    TrailingBytes(usize),
}

/// Appends `parameter_sets` (only when given) and then every NAL unit of the AVCC `data`
/// to `out`, each behind a four-byte start code. On error `out` is left as it was.
pub fn append_annexb(
    data: &[u8],
    nal_length_size: usize,
    parameter_sets: &[&[u8]],
    out: &mut Vec<u8>,
) -> Result<(), AnnexBError> {
    let start = out.len();
    let result = append_inner(data, nal_length_size, parameter_sets, out);
    if result.is_err() {
        out.truncate(start);
    }
    result
}

fn append_inner(
    data: &[u8],
    nal_length_size: usize,
    parameter_sets: &[&[u8]],
    out: &mut Vec<u8>,
) -> Result<(), AnnexBError> {
    if !(1..=4).contains(&nal_length_size) {
        return Err(AnnexBError::BadLengthSize(nal_length_size));
    }
    for ps in parameter_sets {
        if ps.is_empty() {
            return Err(AnnexBError::EmptyParameterSet);
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(ps);
    }
    let mut offset = 0;
    while offset + nal_length_size <= data.len() {
        let mut len: u64 = 0;
        for b in &data[offset..offset + nal_length_size] {
            len = (len << 8) | u64::from(*b);
        }
        let nal_at = offset;
        offset += nal_length_size;
        if len == 0 {
            return Err(AnnexBError::ZeroLengthNal(nal_at));
        }
        let left = data.len() - offset;
        if len > left as u64 {
            return Err(AnnexBError::Overrun { offset: nal_at, len, left });
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&data[offset..offset + len as usize]);
        offset += len as usize;
    }
    if offset != data.len() {
        return Err(AnnexBError::TrailingBytes(data.len() - offset));
    }
    Ok(())
}

/// HEVC NAL unit type from the first header byte.
pub fn hevc_nal_type(first_byte: u8) -> u8 {
    (first_byte >> 1) & 0x3f
}

pub const HEVC_VPS: u8 = 32;

/// Splits an Annex B buffer into its NAL units (without start codes). Accepts three- and
/// four-byte start codes. Used by tests and the `vt-encode` report.
pub fn split_nal_units(annexb: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new(); // (index of first start-code byte, payload start)
    let mut i = 0;
    while i + 3 <= annexb.len() {
        if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
            let begin = if i > 0 && annexb[i - 1] == 0 { i - 1 } else { i };
            starts.push((begin, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::new();
    for (n, (_, payload)) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(annexb.len(), |(b, _)| *b);
        units.push(&annexb[*payload..end]);
    }
    units
}

/// Splits an HEVC Annex B stream into access units, each a slice of `annexb` with its start
/// codes, and says whether it holds an IRAP picture (a keyframe). A new access unit starts at
/// the first AUD, VPS, SPS, PPS or prefix SEI after a picture, or at a slice that begins a new
/// picture (`first_slice_segment_in_pic_flag`), as in H.265 section 7.4.2.4.4.
pub fn split_hevc_access_units(annexb: &[u8]) -> Vec<(&[u8], bool)> {
    // (start-code begin, payload start) for every NAL unit.
    let mut nals = Vec::new();
    let mut i = 0;
    while i + 3 <= annexb.len() {
        if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
            let begin = if i > 0 && annexb[i - 1] == 0 { i - 1 } else { i };
            nals.push((begin, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::new();
    let (mut au_start, mut has_picture, mut irap) = (None::<usize>, false, false);
    for &(begin, payload) in &nals {
        let Some(&header) = annexb.get(payload) else { continue };
        let kind = hevc_nal_type(header);
        let vcl = kind < 32;
        let first_slice = vcl && annexb.get(payload + 2).is_some_and(|b| b & 0x80 != 0);
        let starts_au = matches!(kind, 32..=35 | 39 | 41..=44 | 48..=55) || first_slice;
        if starts_au && has_picture {
            if let Some(start) = au_start {
                units.push((&annexb[start..begin], irap));
            }
            au_start = None;
            has_picture = false;
            irap = false;
        }
        au_start.get_or_insert(begin);
        if vcl {
            has_picture = true;
            irap |= (16..=23).contains(&kind);
        }
    }
    if let Some(start) = au_start
        && has_picture
    {
        units.push((&annexb[start..], irap));
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_access_units_split_at_parameter_sets_and_first_slices() {
        let sc = [0u8, 0, 0, 1];
        let nal = |kind: u8, first_slice: bool| -> Vec<u8> {
            let mut v = sc.to_vec();
            v.extend([kind << 1, 1, if first_slice { 0x80 } else { 0 }, 0xAA]);
            v
        };
        // AU 1: VPS SPS PPS IDR(19, two slices). AU 2: TRAIL_R(1). AU 3: AUD + TRAIL_R.
        let stream: Vec<u8> = [
            nal(32, false),
            nal(33, false),
            nal(34, false),
            nal(19, true),
            nal(19, false),
            nal(1, true),
            nal(35, false),
            nal(1, true),
        ]
        .concat();
        let units = split_hevc_access_units(&stream);
        assert_eq!(units.iter().map(|(_, k)| *k).collect::<Vec<_>>(), [true, false, false]);
        assert_eq!(units[0].0.len(), 5 * 8);
        assert_eq!(units[1].0.len(), 8);
        assert_eq!(units[2].0.len(), 16);
        assert_eq!(units.iter().map(|(u, _)| u.len()).sum::<usize>(), stream.len());
    }

    fn avcc(nals: &[&[u8]], size: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for n in nals {
            v.extend_from_slice(&(n.len() as u32).to_be_bytes()[4 - size..]);
            v.extend_from_slice(n);
        }
        v
    }

    #[test]
    fn keyframe_gets_parameter_sets_first() {
        let vps = [0x40, 0x01, 0xAA];
        let sps = [0x42, 0x01, 0xBB, 0xCC];
        let pps = [0x44, 0x01];
        let idr = [0x26, 0x01, 1, 2, 3, 4, 5];
        let data = avcc(&[&idr], 4);
        let mut out = Vec::new();
        append_annexb(&data, 4, &[&vps, &sps, &pps], &mut out).unwrap();
        let units = split_nal_units(&out);
        assert_eq!(units, vec![&vps[..], &sps[..], &pps[..], &idr[..]]);
        assert_eq!(hevc_nal_type(units[0][0]), HEVC_VPS);
        assert_eq!(&out[..4], &START_CODE);
    }

    #[test]
    fn delta_frame_has_no_parameter_sets_and_several_nals() {
        let a = [0x02, 0x01, 9, 9];
        let b = [0x4E, 0x01, 7];
        let data = avcc(&[&a, &b], 4);
        let mut out = b"prefix".to_vec();
        append_annexb(&data, 4, &[], &mut out).unwrap();
        assert_eq!(&out[..6], b"prefix");
        assert_eq!(split_nal_units(&out[6..]), vec![&a[..], &b[..]]);
    }

    #[test]
    fn two_byte_lengths_work() {
        let a = [1u8, 2, 3];
        let data = avcc(&[&a], 2);
        let mut out = Vec::new();
        append_annexb(&data, 2, &[], &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 1, 2, 3]);
    }

    #[test]
    fn malformed_input_is_refused_and_leaves_the_output_untouched() {
        let mut out = b"keep".to_vec();
        let ps: &[u8] = &[0x40, 1];
        // zero-length NAL
        assert_eq!(
            append_annexb(&[0, 0, 0, 0, 1, 2], 4, &[ps], &mut out),
            Err(AnnexBError::ZeroLengthNal(0))
        );
        // length overruns the buffer
        assert_eq!(
            append_annexb(&[0, 0, 0, 9, 1, 2], 4, &[], &mut out),
            Err(AnnexBError::Overrun { offset: 0, len: 9, left: 2 })
        );
        // trailing bytes shorter than a length field
        assert_eq!(
            append_annexb(&[0, 0, 0, 1, 7, 1, 1], 4, &[], &mut out),
            Err(AnnexBError::TrailingBytes(2))
        );
        assert_eq!(append_annexb(&[1], 0, &[], &mut out), Err(AnnexBError::BadLengthSize(0)));
        assert_eq!(append_annexb(&[0, 0, 0, 1, 7], 4, &[&[]], &mut out), Err(AnnexBError::EmptyParameterSet));
        assert_eq!(out, b"keep");
    }

    #[test]
    fn huge_length_does_not_overflow() {
        let mut out = Vec::new();
        let err = append_annexb(&[0xFF, 0xFF, 0xFF, 0xFF, 1], 4, &[], &mut out).unwrap_err();
        assert!(matches!(err, AnnexBError::Overrun { .. }));
    }

    #[test]
    fn splitter_handles_three_byte_start_codes() {
        let buf = [0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 2, 3];
        assert_eq!(split_nal_units(&buf), vec![&[0x40u8, 1][..], &[0x42u8, 2, 3][..]]);
    }
}
