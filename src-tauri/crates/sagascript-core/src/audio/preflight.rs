//! Preflight container and header bounds validation before handing a media file
//! to Symphonia (SAGA-319).
//!
//! Symphonia 0.5.5 allocates several buffers directly from file-declared sizes
//! before Sagascript's decode budget runs:
//! - ISOMP4 `stsz` sample counts (`atoms/stsz.rs`) and packet lengths (`demuxer.rs`)
//! - Matroska/WebM EBML binary/string element lengths (`ebml.rs`)
//! - Vorbis setup codebook tables (`entries * dimensions` floats, `codebook.rs`)
//!
//! This module inspects container headers with strictly bounded reads (zero
//! file-controlled allocations) and rejects implausible declarations before
//! Symphonia probes or decodes the stream.

use std::io::{BufReader, Read, Seek, SeekFrom};

use crate::error::DictationError;

/// Maximum declared sample count in a variable-size ISOMP4 `stsz` box (16M samples ≈ 64 MiB `Vec<u32>`).
const MAX_MP4_STSZ_SAMPLES: u32 = 16_000_000;
/// Maximum declared single packet/sample size in ISOMP4 or leaf element size in MKV (64 MiB).
const MAX_PACKET_OR_LEAF_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum ISOMP4 box nesting depth and total boxes visited during preflight.
const MAX_MP4_DEPTH: usize = 16;
const MAX_MP4_BOXES: usize = 16_384;
/// Maximum Matroska/WebM EBML nesting depth and elements visited during preflight.
const MAX_MKV_DEPTH: usize = 16;
const MAX_MKV_ELEMENTS: usize = 250_000;
/// Maximum Ogg pages and header bytes scanned to locate the Vorbis setup packet.
const MAX_OGG_HEADER_PAGES: usize = 256;
const MAX_OGG_SETUP_PACKET_BYTES: usize = 2 * 1024 * 1024;
/// Maximum total floats allocated across all Vorbis setup codebooks (16M floats = 64 MiB).
const MAX_VORBIS_CODEBOOK_FLOATS: u64 = 16_000_000;
/// Maximum total entries across all Vorbis setup codebooks (guards `dimensions == 0` bypass).
const MAX_VORBIS_CODEBOOK_ENTRIES: u64 = 1_000_000;
/// Maximum `CodecPrivate` payload scanned in MKV for Xiph-laced Vorbis setup headers.
const MAX_MKV_CODEC_PRIVATE_BYTES: usize = 2 * 1024 * 1024;

fn preflight_error(detail: &str) -> DictationError {
    DictationError::FileDecodeError(format!(
        "Audio container header exceeds safe allocation bounds ({detail}); aborting before decode"
    ))
}

/// Validate container headers before handing `reader` to Symphonia, then rewind to byte 0.
pub(crate) fn validate_media_container<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<(), DictationError> {
    let mut buffered = BufReader::new(reader);
    let mut start_offset = 0u64;
    let mut magic = [0u8; 12];
    let mut n = read_up_to(&mut buffered, &mut magic)?;

    // Symphonia's probe skips leading ID3v2 tags before inspecting container magic.
    if n >= 10 && &magic[..3] == b"ID3" {
        let tag_size = (u64::from(magic[6] & 0x7F) << 21)
            | (u64::from(magic[7] & 0x7F) << 14)
            | (u64::from(magic[8] & 0x7F) << 7)
            | u64::from(magic[9] & 0x7F);
        let footer = if (magic[5] & 0x10) != 0 { 10u64 } else { 0u64 };
        let next_pos = 10u64.saturating_add(tag_size).saturating_add(footer);
        if next_pos < file_len {
            start_offset = next_pos;
            buffered.seek(SeekFrom::Start(start_offset)).map_err(|e| {
                DictationError::FileDecodeError(format!("Failed to seek past ID3v2 header: {e}"))
            })?;
            n = read_up_to(&mut buffered, &mut magic)?;
        }
    }

    buffered.seek(SeekFrom::Start(start_offset)).map_err(|e| {
        DictationError::FileDecodeError(format!("Failed to rewind audio file: {e}"))
    })?;

    if n >= 4 && &magic[..4] == b"OggS" {
        validate_ogg_vorbis(&mut buffered, file_len)?;
    } else if n >= 4 && magic[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        validate_mkv_ebml(&mut buffered, start_offset, file_len)?;
    } else if n >= 8 && is_isomp4_top_box(&magic[4..8]) {
        validate_isomp4(&mut buffered, start_offset, file_len)?;
    }

    buffered
        .into_inner()
        .seek(SeekFrom::Start(0))
        .map_err(|e| {
            DictationError::FileDecodeError(format!("Failed to rewind audio file: {e}"))
        })?;
    Ok(())
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, DictationError> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(DictationError::FileDecodeError(format!(
                    "Failed to read audio header: {e}"
                )));
            }
        }
    }
    Ok(total)
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<bool, DictationError> {
    let n = read_up_to(reader, buf)?;
    Ok(n == buf.len())
}

// ---------------------------------------------------------------------------
// ISOMP4 / QuickTime preflight (`stsz` sample count & sample size bounds)
// ---------------------------------------------------------------------------

fn is_isomp4_top_box(fourcc: &[u8]) -> bool {
    matches!(
        fourcc,
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pdin" | b"moof"
    )
}

fn is_isomp4_container_box(fourcc: &[u8; 4]) -> bool {
    matches!(
        fourcc,
        b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"udta" | b"moof" | b"traf"
    )
}

fn validate_isomp4<R: Read + Seek>(
    reader: &mut R,
    start_offset: u64,
    file_len: u64,
) -> Result<(), DictationError> {
    let mut visited = 0usize;
    walk_mp4_boxes(reader, start_offset, file_len, file_len, 0, &mut visited)
}

fn walk_mp4_boxes<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    file_len: u64,
    depth: usize,
    visited: &mut usize,
) -> Result<(), DictationError> {
    if depth > MAX_MP4_DEPTH {
        return Ok(());
    }
    let mut pos = start;
    while pos.saturating_add(8) <= end && *visited < MAX_MP4_BOXES {
        *visited += 1;
        reader
            .seek(SeekFrom::Start(pos))
            .map_err(|e| DictationError::FileDecodeError(format!("Failed to seek MP4 box: {e}")))?;
        let mut hdr = [0u8; 8];
        if !read_exact_or_eof(reader, &mut hdr)? {
            break;
        }
        let raw_size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, header_len) = match raw_size {
            0 => (end.saturating_sub(pos), 8u64),
            1 => {
                let mut ext = [0u8; 8];
                if !read_exact_or_eof(reader, &mut ext)? {
                    break;
                }
                (u64::from_be_bytes(ext), 16u64)
            }
            n => (u64::from(n), 8u64),
        };
        if box_size < header_len {
            break;
        }
        let payload_start = pos.saturating_add(header_len);
        let box_end = pos.saturating_add(box_size).min(end);

        if fourcc == *b"stsz" {
            validate_mp4_stsz(reader, payload_start, box_end, file_len)?;
        } else if is_isomp4_container_box(&fourcc) {
            walk_mp4_boxes(reader, payload_start, box_end, file_len, depth + 1, visited)?;
        }

        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
    Ok(())
}

fn validate_mp4_stsz<R: Read + Seek>(
    reader: &mut R,
    payload_start: u64,
    box_end: u64,
    file_len: u64,
) -> Result<(), DictationError> {
    let payload_len = box_end.saturating_sub(payload_start);
    if payload_len < 12 {
        return Ok(());
    }
    reader.seek(SeekFrom::Start(payload_start)).map_err(|e| {
        DictationError::FileDecodeError(format!("Failed to seek MP4 stsz box: {e}"))
    })?;
    let mut header = [0u8; 12];
    if !read_exact_or_eof(reader, &mut header)? {
        return Ok(());
    }
    // Bytes 0..4 = version + flags, 4..8 = uniform sample_size, 8..12 = sample_count.
    let uniform_sample_size = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    let sample_count = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);

    if u64::from(uniform_sample_size) > MAX_PACKET_OR_LEAF_BYTES
        || (file_len > 0 && u64::from(uniform_sample_size) > file_len)
    {
        return Err(preflight_error(
            "ISOMP4 stsz uniform sample size exceeds safe limit",
        ));
    }
    // Only variable-size stsz tables allocate `Vec<u32>` of `sample_count` in Symphonia.
    // Uncompressed QuickTime/MOV PCM uses a fixed `uniform_sample_size` with 1 sample per
    // frame (>16M samples for >5.8 min at 48 kHz) and allocates no table.
    if uniform_sample_size == 0 && sample_count > 0 {
        if sample_count > MAX_MP4_STSZ_SAMPLES {
            return Err(preflight_error(
                "ISOMP4 stsz sample count exceeds safe limit",
            ));
        }
        let table_bytes = u64::from(sample_count).saturating_mul(4);
        let available_table_bytes = payload_len.saturating_sub(12);
        if table_bytes > available_table_bytes {
            return Err(preflight_error(
                "ISOMP4 stsz sample count exceeds remaining box bytes",
            ));
        }
        // Scan sample-size table in fixed 4 KiB chunks (zero file-controlled allocation).
        let mut remaining = sample_count as usize;
        let mut buf = [0u8; 4096];
        while remaining > 0 {
            let batch_entries = remaining.min(buf.len() / 4);
            let byte_len = batch_entries * 4;
            if !read_exact_or_eof(reader, &mut buf[..byte_len])? {
                break;
            }
            for &chunk in buf[..byte_len].as_chunks::<4>().0 {
                let sz = u32::from_be_bytes(chunk);
                if u64::from(sz) > MAX_PACKET_OR_LEAF_BYTES
                    || (file_len > 0 && u64::from(sz) > file_len)
                {
                    return Err(preflight_error(
                        "ISOMP4 stsz entry sample size exceeds safe limit",
                    ));
                }
            }
            remaining -= batch_entries;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Matroska / WebM EBML preflight (leaf element size & Vorbis CodecPrivate)
// ---------------------------------------------------------------------------

fn read_ebml_id<R: Read>(reader: &mut R) -> Result<Option<(u32, u64)>, DictationError> {
    let mut first = [0u8; 1];
    if !read_exact_or_eof(reader, &mut first)? {
        return Ok(None);
    }
    let lead = first[0].leading_zeros() as usize;
    if lead >= 4 {
        return Ok(None);
    }
    let len = lead + 1;
    let mut id = u32::from(first[0]);
    if len > 1 {
        let mut rest = [0u8; 3];
        if !read_exact_or_eof(reader, &mut rest[..len - 1])? {
            return Ok(None);
        }
        for &b in &rest[..len - 1] {
            id = (id << 8) | u32::from(b);
        }
    }
    Ok(Some((id, len as u64)))
}

fn read_ebml_size<R: Read>(reader: &mut R) -> Result<Option<(Option<u64>, u64)>, DictationError> {
    let mut first = [0u8; 1];
    if !read_exact_or_eof(reader, &mut first)? {
        return Ok(None);
    }
    let lead = first[0].leading_zeros() as usize;
    if lead >= 8 {
        return Ok(None);
    }
    let len = lead + 1;
    let mask = 0xFFu8.checked_shr(len as u32).unwrap_or(0);
    let mut val = u64::from(first[0] & mask);
    let mut all_ones = (first[0] & mask) == mask;
    if len > 1 {
        let mut rest = [0u8; 7];
        if !read_exact_or_eof(reader, &mut rest[..len - 1])? {
            return Ok(None);
        }
        for &b in &rest[..len - 1] {
            if b != 0xFF {
                all_ones = false;
            }
            val = (val << 8) | u64::from(b);
        }
    }
    Ok(Some((if all_ones { None } else { Some(val) }, len as u64)))
}

fn is_mkv_master_element(id: u32) -> bool {
    matches!(
        id,
        0x1A45_DFA3 // EBML
            | 0x1853_8067 // Segment
            | 0x114D_9B74 // SeekHead
            | 0x4DBB // Seek
            | 0x1549_A966 // Info
            | 0x1654_AE6B // Tracks
            | 0xAE // TrackEntry
            | 0xE1 // Audio
            | 0x6D80 // ContentEncodings
            | 0x6240 // ContentEncoding
            | 0x1941_A469 // Attachments
            | 0x61A7 // AttachedFile
            | 0x1254_C367 // Tags
            | 0x7373 // Tag
            | 0x1C53_BB6B // Cues
            | 0xBB // CuePoint
            | 0x1043_A770 // Chapters
            | 0x1F43_B675 // Cluster
            | 0xA0 // BlockGroup
    )
}

fn validate_mkv_ebml<R: Read + Seek>(
    reader: &mut R,
    start_offset: u64,
    file_len: u64,
) -> Result<(), DictationError> {
    let mut visited = 0usize;
    walk_ebml_elements(reader, start_offset, file_len, 0, false, &mut visited)?;
    Ok(())
}

fn walk_ebml_elements<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: usize,
    inside_cluster: bool,
    visited: &mut usize,
) -> Result<u64, DictationError> {
    if depth > MAX_MKV_DEPTH {
        return Ok(start);
    }
    let mut pos = start;
    while pos < end && *visited < MAX_MKV_ELEMENTS {
        *visited += 1;
        reader.seek(SeekFrom::Start(pos)).map_err(|e| {
            DictationError::FileDecodeError(format!("Failed to seek MKV element: {e}"))
        })?;
        let Some((id, id_len)) = read_ebml_id(reader)? else {
            break;
        };
        // An unknown-size Cluster ends as soon as the next sibling Cluster or top-level
        // Segment section starts, so clusters never nest recursively.
        if inside_cluster
            && matches!(
                id,
                0x1F43_B675 | 0x1C53_BB6B | 0x1254_C367 | 0x1941_A469 | 0x1043_A770 | 0x114D_9B74
            )
        {
            return Ok(pos);
        }
        let Some((size_opt, size_len)) = read_ebml_size(reader)? else {
            break;
        };
        let data_start = pos.saturating_add(id_len).saturating_add(size_len);

        if is_mkv_master_element(id) {
            let child_end = match size_opt {
                Some(sz) => data_start.saturating_add(sz).min(end),
                None => end,
            };
            let resumed = walk_ebml_elements(
                reader,
                data_start,
                child_end,
                depth + 1,
                id == 0x1F43_B675,
                visited,
            )?;
            let next = if size_opt.is_none() {
                resumed
            } else {
                child_end
            };
            if next <= pos {
                break;
            }
            pos = next;
        } else {
            let Some(size) = size_opt else {
                return Err(preflight_error(
                    "MKV/WebM leaf EBML element has unknown size",
                ));
            };
            if size > MAX_PACKET_OR_LEAF_BYTES {
                return Err(preflight_error(
                    "MKV/WebM EBML element length exceeds safe allocation bounds",
                ));
            }
            // CodecPrivate (0x63A2) may hold Xiph-laced Vorbis setup headers.
            if id == 0x63A2 && size <= MAX_MKV_CODEC_PRIVATE_BYTES as u64 {
                let mut payload = vec![0u8; size as usize];
                if read_exact_or_eof(reader, &mut payload)? {
                    validate_xiph_vorbis_codec_private(&payload)?;
                }
            }
            let next = data_start.saturating_add(size);
            if next <= pos || next > end {
                break;
            }
            pos = next;
        }
    }
    Ok(pos)
}

fn validate_xiph_vorbis_codec_private(data: &[u8]) -> Result<(), DictationError> {
    // Xiph lacing for Vorbis in Matroska: 1 byte (count-1 == 2), then 2 laced lengths,
    // followed by identification (\x01vorbis), comment (\x03vorbis), setup (\x05vorbis).
    if data.len() < 10 || data[0] != 2 {
        return Ok(());
    }
    let mut idx = 1usize;
    let mut read_laced_len = || -> Option<usize> {
        let mut total = 0usize;
        loop {
            let b = *data.get(idx)?;
            idx += 1;
            total = total.checked_add(usize::from(b))?;
            if b < 255 {
                return Some(total);
            }
        }
    };
    let Some(id_len) = read_laced_len() else {
        return Ok(());
    };
    let Some(comment_len) = read_laced_len() else {
        return Ok(());
    };
    let Some(setup_start) = idx
        .checked_add(id_len)
        .and_then(|v| v.checked_add(comment_len))
    else {
        return Ok(());
    };
    if let Some(setup_pkt) = data.get(setup_start..) {
        if setup_pkt.len() >= 7 && &setup_pkt[..7] == b"\x05vorbis" {
            validate_vorbis_setup_packet(setup_pkt)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Ogg Vorbis setup packet preflight (`codebook.rs` entries * dimensions)
// ---------------------------------------------------------------------------

fn validate_ogg_vorbis<R: Read + Seek>(
    reader: &mut R,
    _file_len: u64,
) -> Result<(), DictationError> {
    let mut packet = Vec::new();
    let mut saw_vorbis_id = false;
    let mut pages = 0usize;

    while pages < MAX_OGG_HEADER_PAGES {
        pages += 1;
        let mut hdr = [0u8; 27];
        if !read_exact_or_eof(reader, &mut hdr)? || &hdr[..4] != b"OggS" {
            break;
        }
        let header_type = hdr[5];
        let seg_count = usize::from(hdr[26]);
        let mut seg_table = [0u8; 255];
        if !read_exact_or_eof(reader, &mut seg_table[..seg_count])? {
            break;
        }
        let mut page_body_len = 0usize;
        for &s in &seg_table[..seg_count] {
            page_body_len += usize::from(s);
        }
        let mut body = vec![0u8; page_body_len];
        if !read_exact_or_eof(reader, &mut body)? {
            break;
        }
        if (header_type & 0x01) == 0 {
            packet.clear();
        }
        let mut offset = 0usize;
        for &seg_len in &seg_table[..seg_count] {
            let n = usize::from(seg_len);
            let is_comment_or_non_setup = packet.len() >= 7
                && (&packet[..7] == b"\x03vorbis" || packet.starts_with(b"OpusTags"));
            if !is_comment_or_non_setup {
                if packet.len().saturating_add(n) > MAX_OGG_SETUP_PACKET_BYTES {
                    return Err(preflight_error(
                        "Ogg header packet exceeds safe preflight size",
                    ));
                }
                packet.extend_from_slice(&body[offset..offset + n]);
            }
            offset += n;
            if seg_len < 255 {
                if packet.len() >= 7 && &packet[..7] == b"\x01vorbis" {
                    saw_vorbis_id = true;
                } else if saw_vorbis_id && packet.len() >= 7 && &packet[..7] == b"\x05vorbis" {
                    validate_vorbis_setup_packet(&packet)?;
                    return Ok(());
                } else if !saw_vorbis_id && pages > 2 {
                    // Not a Vorbis stream (e.g. Ogg Opus / FLAC).
                    return Ok(());
                }
                packet.clear();
            }
        }
    }
    Ok(())
}

/// LSB-first bit reader for Vorbis I setup packets.
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bits(&mut self, count: u32) -> Option<u32> {
        if count == 0 {
            return Some(0);
        }
        if count > 32 {
            return None;
        }
        let total_bits = self.data.len().checked_mul(8)?;
        if self.bit_pos.checked_add(count as usize)? > total_bits {
            return None;
        }
        let mut out = 0u32;
        for i in 0..count {
            let pos = self.bit_pos + i as usize;
            let bit = (self.data[pos / 8] >> (pos % 8)) & 1;
            out |= u32::from(bit) << i;
        }
        self.bit_pos += count as usize;
        Some(out)
    }

    fn skip_bits(&mut self, count: u64) -> Option<()> {
        let total_bits = (self.data.len() as u64).checked_mul(8)?;
        let next = (self.bit_pos as u64).checked_add(count)?;
        if next > total_bits {
            return None;
        }
        self.bit_pos = next as usize;
        Some(())
    }
}

fn ilog(v: u32) -> u32 {
    32 - v.leading_zeros()
}

/// Compute `floor(entries^(1/dimensions))` matching Vorbis I spec `lookup1_values`.
fn lookup1_values(entries: u32, dimensions: u32) -> u64 {
    if dimensions == 0 || entries == 0 {
        return 0;
    }
    let mut r = (f64::from(entries).powf(1.0 / f64::from(dimensions))).floor() as u64;
    while r > 0
        && r.checked_pow(dimensions)
            .is_none_or(|p| p > u64::from(entries))
    {
        r -= 1;
    }
    while r
        .saturating_add(1)
        .checked_pow(dimensions)
        .is_some_and(|p| p <= u64::from(entries))
    {
        r += 1;
    }
    r
}

fn validate_vorbis_setup_packet(packet: &[u8]) -> Result<(), DictationError> {
    if packet.len() < 8 || &packet[..7] != b"\x05vorbis" {
        return Ok(());
    }
    let mut br = BitReader::new(&packet[7..]);
    let Some(cb_count_minus_1) = br.read_bits(8) else {
        return Ok(());
    };
    let codebook_count = cb_count_minus_1 + 1;
    let mut total_floats: u64 = 0;
    let mut total_entries: u64 = 0;

    for _ in 0..codebook_count {
        let Some(sync) = br.read_bits(24) else {
            break;
        };
        if sync != 0x56_4342 {
            break;
        }
        let Some(dimensions) = br.read_bits(16) else {
            break;
        };
        let Some(entries) = br.read_bits(24) else {
            break;
        };

        let floats = u64::from(entries).saturating_mul(u64::from(dimensions));
        total_floats = total_floats.saturating_add(floats);
        total_entries = total_entries.saturating_add(u64::from(entries));
        if floats > MAX_VORBIS_CODEBOOK_FLOATS
            || total_floats > MAX_VORBIS_CODEBOOK_FLOATS
            || total_entries > MAX_VORBIS_CODEBOOK_ENTRIES
        {
            return Err(preflight_error(
                "Vorbis codebook entries*dimensions exceeds safe allocation limit",
            ));
        }

        // Advance past codeword lengths and VQ lookup table so subsequent codebooks are checked.
        if !skip_vorbis_codebook_body(&mut br, entries, dimensions) {
            break;
        }
    }
    Ok(())
}

fn skip_vorbis_codebook_body(br: &mut BitReader<'_>, entries: u32, dimensions: u32) -> bool {
    let Some(ordered) = br.read_bits(1) else {
        return false;
    };
    if ordered == 1 {
        if br.skip_bits(5).is_none() {
            return false;
        }
        let mut current = 0u32;
        while current < entries {
            let bits = ilog(entries.saturating_sub(current));
            let Some(num) = br.read_bits(bits) else {
                return false;
            };
            if num == 0 {
                return false;
            }
            current = current.saturating_add(num);
        }
    } else {
        let Some(sparse) = br.read_bits(1) else {
            return false;
        };
        for _ in 0..entries {
            if sparse == 1 {
                let Some(flag) = br.read_bits(1) else {
                    return false;
                };
                if flag == 0 {
                    continue;
                }
            }
            if br.skip_bits(5).is_none() {
                return false;
            }
        }
    }

    let Some(lookup_type) = br.read_bits(4) else {
        return false;
    };
    if lookup_type == 1 || lookup_type == 2 {
        // min_value (32) + delta_value (32) + value_bits (4) + sequence_p (1) = 69 bits.
        if br.skip_bits(64).is_none() {
            return false;
        }
        let Some(value_bits_minus_1) = br.read_bits(4) else {
            return false;
        };
        if br.skip_bits(1).is_none() {
            return false;
        }
        let value_bits = u64::from(value_bits_minus_1 + 1);
        let lookup_values = if lookup_type == 1 {
            lookup1_values(entries, dimensions)
        } else {
            u64::from(entries).saturating_mul(u64::from(dimensions))
        };
        let Some(skip) = lookup_values.checked_mul(value_bits) else {
            return false;
        };
        if br.skip_bits(skip).is_none() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    fn ogg_page(header_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"OggS");
        out.push(0); // version
        out.push(header_type);
        out.extend_from_slice(&0u64.to_le_bytes()); // granule
        out.extend_from_slice(&1u32.to_le_bytes()); // serial
        out.extend_from_slice(&0u32.to_le_bytes()); // seq
        out.extend_from_slice(&0u32.to_le_bytes()); // crc
        let mut segs = Vec::new();
        let mut rem = payload.len();
        while rem >= 255 {
            segs.push(255u8);
            rem -= 255;
        }
        segs.push(rem as u8);
        out.push(segs.len() as u8);
        out.extend_from_slice(&segs);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn rejects_crafted_mp4_huge_stsz_sample_count() {
        // Small MP4 claiming 500_000_000 variable-size samples in stsz (~2 GiB Vec<u32> in Symphonia).
        let mut stsz_payload = vec![0u8; 12];
        stsz_payload[4..8].copy_from_slice(&0u32.to_be_bytes()); // variable sample sizes
        stsz_payload[8..12].copy_from_slice(&500_000_000u32.to_be_bytes());
        let stbl = mp4_box(b"stbl", &mp4_box(b"stsz", &stsz_payload));
        let moov = mp4_box(
            b"moov",
            &mp4_box(b"trak", &mp4_box(b"mdia", &mp4_box(b"minf", &stbl))),
        );
        let mut file_bytes = mp4_box(b"ftyp", b"isom\0\0\x02\0isom");
        file_bytes.extend_from_slice(&moov);

        let len = file_bytes.len() as u64;
        let mut cursor = Cursor::new(file_bytes.clone());
        let err = validate_media_container(&mut cursor, len).unwrap_err();
        assert!(
            err.to_string().contains("ISOMP4 stsz sample count"),
            "unexpected error: {err}"
        );

        // Prepending an ID3v2 tag must not bypass container preflight.
        let mut with_id3 = vec![b'I', b'D', b'3', 3, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0];
        with_id3.extend_from_slice(&file_bytes);
        let id3_len = with_id3.len() as u64;
        assert!(validate_media_container(&mut Cursor::new(with_id3), id3_len).is_err());
    }

    #[test]
    fn admits_long_uniform_pcm_quicktime_mov_and_rejects_zero_dim_vorbis() {
        // QuickTime/MOV uncompressed PCM with fixed uniform_sample_size = 4 and 30M frames
        // (>10 min at 48 kHz) allocates no per-sample table in Symphonia and must be admitted.
        let mut stsz_payload = vec![0u8; 12];
        stsz_payload[4..8].copy_from_slice(&4u32.to_be_bytes());
        stsz_payload[8..12].copy_from_slice(&30_000_000u32.to_be_bytes());
        let stbl = mp4_box(b"stbl", &mp4_box(b"stsz", &stsz_payload));
        let moov = mp4_box(
            b"moov",
            &mp4_box(b"trak", &mp4_box(b"mdia", &mp4_box(b"minf", &stbl))),
        );
        let mut mov = mp4_box(b"ftyp", b"qt  \0\0\0\0qt  ");
        mov.extend_from_slice(&moov);
        let len = mov.len() as u64;
        validate_media_container(&mut Cursor::new(mov), len).unwrap();

        // Vorbis codebook with dimensions=0 and 2M entries must still be rejected.
        let mut id_pkt = b"\x01vorbis".to_vec();
        id_pkt.extend_from_slice(&[0u8; 23]);
        let mut setup_pkt = b"\x05vorbis".to_vec();
        setup_pkt.push(0);
        setup_pkt.extend_from_slice(&[0x42, 0x43, 0x56]);
        setup_pkt.extend_from_slice(&0u16.to_le_bytes()); // dimensions = 0
        let entries: u32 = 2_000_000;
        setup_pkt.push((entries & 0xFF) as u8);
        setup_pkt.push(((entries >> 8) & 0xFF) as u8);
        setup_pkt.push(((entries >> 16) & 0xFF) as u8);
        let mut ogg = ogg_page(0x02, &id_pkt);
        ogg.extend_from_slice(&ogg_page(0x00, &setup_pkt));
        let ogg_len = ogg.len() as u64;
        assert!(validate_media_container(&mut Cursor::new(ogg), ogg_len).is_err());
    }

    #[test]
    fn rejects_crafted_mp4_huge_stsz_packet_size() {
        // Small MP4 with 1 sample declaring a 256 MiB packet size.
        let mut stsz_payload = vec![0u8; 16];
        stsz_payload[4..8].copy_from_slice(&0u32.to_be_bytes()); // variable sizes
        stsz_payload[8..12].copy_from_slice(&1u32.to_be_bytes()); // 1 sample
        stsz_payload[12..16].copy_from_slice(&(256 * 1024 * 1024u32).to_be_bytes());
        let stbl = mp4_box(b"stbl", &mp4_box(b"stsz", &stsz_payload));
        let moov = mp4_box(
            b"moov",
            &mp4_box(b"trak", &mp4_box(b"mdia", &mp4_box(b"minf", &stbl))),
        );
        let mut file_bytes = mp4_box(b"ftyp", b"isom\0\0\x02\0isom");
        file_bytes.extend_from_slice(&moov);

        let len = file_bytes.len() as u64;
        let mut cursor = Cursor::new(file_bytes);
        let err = validate_media_container(&mut cursor, len).unwrap_err();
        assert!(
            err.to_string().contains("ISOMP4 stsz entry sample size"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_crafted_mkv_huge_ebml_string_element() {
        // EBML header + DocType (0x4282) declaring 1 GiB length in a 20-byte file.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]); // EBML master ID
        bytes.push(0x90); // size = 16
        bytes.extend_from_slice(&[0x42, 0x82]); // DocType string leaf element
                                                // 4-byte VINT for 0x10_4000_0000 -> use 5-byte VINT (0x08 | 0x40000000 = 1 GiB):
        bytes.extend_from_slice(&[0x08, 0x40, 0x00, 0x00, 0x00]);
        bytes.extend_from_slice(b"webm");

        let len = bytes.len() as u64;
        let mut cursor = Cursor::new(bytes);
        let err = validate_media_container(&mut cursor, len).unwrap_err();
        assert!(
            err.to_string().contains("MKV/WebM EBML element length"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_crafted_ogg_vorbis_huge_codebook_allocation() {
        // Identification packet (\x01vorbis) + Setup packet (\x05vorbis) claiming
        // 1 codebook with dimensions=65535, entries=16_000_000 (~1 trillion floats!).
        let mut id_pkt = b"\x01vorbis".to_vec();
        id_pkt.extend_from_slice(&[0u8; 23]);

        let mut setup_pkt = b"\x05vorbis".to_vec();
        setup_pkt.push(0); // codebook_count - 1 = 0 (1 codebook)
        setup_pkt.extend_from_slice(&[0x42, 0x43, 0x56]); // sync 0x564342 (LSB-first)
        setup_pkt.extend_from_slice(&65535u16.to_le_bytes()); // dimensions
        let entries: u32 = 16_000_000;
        setup_pkt.push((entries & 0xFF) as u8);
        setup_pkt.push(((entries >> 8) & 0xFF) as u8);
        setup_pkt.push(((entries >> 16) & 0xFF) as u8);

        let mut ogg = ogg_page(0x02, &id_pkt);
        ogg.extend_from_slice(&ogg_page(0x00, &setup_pkt));

        let len = ogg.len() as u64;
        let mut cursor = Cursor::new(ogg);
        let err = validate_media_container(&mut cursor, len).unwrap_err();
        assert!(
            err.to_string().contains("Vorbis codebook"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn admits_valid_small_mp4_mkv_and_vorbis_headers() {
        // Valid MP4 with 2 small samples.
        let mut stsz_payload = vec![0u8; 20];
        stsz_payload[8..12].copy_from_slice(&2u32.to_be_bytes());
        stsz_payload[12..16].copy_from_slice(&10u32.to_be_bytes());
        stsz_payload[16..20].copy_from_slice(&12u32.to_be_bytes());
        let stbl = mp4_box(b"stbl", &mp4_box(b"stsz", &stsz_payload));
        let moov = mp4_box(
            b"moov",
            &mp4_box(b"trak", &mp4_box(b"mdia", &mp4_box(b"minf", &stbl))),
        );
        let mut mp4 = mp4_box(b"ftyp", b"isom\0\0\x02\0isom");
        mp4.extend_from_slice(&moov);
        let mp4_len = mp4.len() as u64;
        validate_media_container(&mut Cursor::new(mp4), mp4_len).unwrap();

        // Valid MKV EBML header with DocType "webm".
        let mkv = vec![
            0x1A, 0x45, 0xDF, 0xA3, 0x87, 0x42, 0x82, 0x84, b'w', b'e', b'b', b'm',
        ];
        let mkv_len = mkv.len() as u64;
        validate_media_container(&mut Cursor::new(mkv), mkv_len).unwrap();

        // Valid small Ogg Vorbis codebook (dimensions=2, entries=16 -> 32 floats).
        let mut id_pkt = b"\x01vorbis".to_vec();
        id_pkt.extend_from_slice(&[0u8; 23]);
        let mut setup_pkt = b"\x05vorbis".to_vec();
        setup_pkt.push(0); // 1 codebook
        setup_pkt.extend_from_slice(&[0x42, 0x43, 0x56]); // sync
        setup_pkt.extend_from_slice(&2u16.to_le_bytes()); // dimensions = 2
        setup_pkt.extend_from_slice(&[16, 0, 0]); // entries = 16
        let mut ogg = ogg_page(0x02, &id_pkt);
        ogg.extend_from_slice(&ogg_page(0x00, &setup_pkt));
        let ogg_len = ogg.len() as u64;
        validate_media_container(&mut Cursor::new(ogg), ogg_len).unwrap();
    }
}
