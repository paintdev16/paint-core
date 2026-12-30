//! Pure-Rust embedded metadata writers (and readers for verification) for
//! WAV (`LIST/INFO`) and MP3 (`ID3v2.3`).

#[cfg(test)]
use std::collections::BTreeMap;

use super::TrackExportMetadata;

/// Embeds `LIST/INFO` metadata (`INAM`, `IART`, `IPRD`, `ITRK`) into a RIFF/WAVE buffer.
/// Returns the input unchanged if it is not a valid RIFF/WAVE payload.
pub(crate) fn embed_wav_info(wav: &[u8], metadata: &TrackExportMetadata) -> Vec<u8> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return wav.to_vec();
    }
    let mut info_items = Vec::new();
    let push_item = |buf: &mut Vec<u8>, id: &[u8; 4], value: &str| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut data = trimmed.as_bytes().to_vec();
        data.push(0); // null-terminated ASCII/UTF-8
        let len = data.len() as u32;
        buf.extend_from_slice(id);
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&data);
        if !len.is_multiple_of(2) {
            buf.push(0); // RIFF word alignment padding
        }
    };

    push_item(&mut info_items, b"INAM", &metadata.title);
    if !metadata.artists.is_empty() {
        push_item(&mut info_items, b"IART", &metadata.artists.join(", "));
    }
    if let Some(album) = &metadata.album {
        push_item(&mut info_items, b"IPRD", album);
    }
    if let Some(track) = metadata.track_number {
        push_item(&mut info_items, b"ITRK", &track.to_string());
    }
    if info_items.is_empty() {
        return wav.to_vec();
    }

    let list_payload_len = (4 + info_items.len()) as u32;
    let mut out = Vec::with_capacity(wav.len() + 8 + list_payload_len as usize);
    out.extend_from_slice(wav);
    if !out.len().is_multiple_of(2) {
        out.push(0);
    }
    out.extend_from_slice(b"LIST");
    out.extend_from_slice(&list_payload_len.to_le_bytes());
    out.extend_from_slice(b"INFO");
    out.extend_from_slice(&info_items);

    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    out
}

/// Reads `LIST/INFO` tags from a RIFF/WAVE buffer.
#[cfg(test)]
pub(crate) fn read_wav_info(wav: &[u8]) -> BTreeMap<String, String> {
    let mut tags = BTreeMap::new();
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return tags;
    }
    let mut pos = 12;
    while pos + 8 <= wav.len() {
        let id = &wav[pos..pos + 4];
        let size = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + size > wav.len() {
            break;
        }
        if id == b"LIST" && size >= 4 && &wav[pos..pos + 4] == b"INFO" {
            let mut inner = pos + 4;
            let end = pos + size;
            while inner + 8 <= end {
                let tag_id = String::from_utf8_lossy(&wav[inner..inner + 4]).into_owned();
                let tag_size =
                    u32::from_le_bytes(wav[inner + 4..inner + 8].try_into().unwrap()) as usize;
                inner += 8;
                if inner + tag_size > end {
                    break;
                }
                let raw = &wav[inner..inner + tag_size];
                let text = String::from_utf8_lossy(raw)
                    .trim_end_matches('\0')
                    .to_owned();
                tags.insert(tag_id, text);
                inner += tag_size + (tag_size % 2);
            }
        }
        pos += size + (size % 2);
    }
    tags
}

/// Prepends an ID3v2.3 tag containing title, artists, album, track number,
/// optional cover art (`APIC`), and optional lyrics (`USLT`).
/// Replaces any existing leading ID3v2 header.
pub(crate) fn embed_id3v2(mp3: &[u8], metadata: &TrackExportMetadata) -> Vec<u8> {
    let body = strip_leading_id3v2(mp3);
    let mut frames = Vec::new();

    if !metadata.title.trim().is_empty() {
        push_id3_text_frame(&mut frames, b"TIT2", metadata.title.trim());
    }
    if !metadata.artists.is_empty() {
        push_id3_text_frame(&mut frames, b"TPE1", &metadata.artists.join("/"));
    }
    if let Some(album) = &metadata.album
        && !album.trim().is_empty()
    {
        push_id3_text_frame(&mut frames, b"TALB", album.trim());
    }
    if let Some(track) = metadata.track_number {
        push_id3_text_frame(&mut frames, b"TRCK", &track.to_string());
    }
    if let Some(lyrics) = &metadata.lyrics {
        let text = lyrics.to_lrc();
        if !text.is_empty() {
            push_id3_uslt_frame(&mut frames, &text);
        }
    }
    if let Some(cover) = &metadata.cover_art
        && !cover.is_empty()
    {
        let mime = metadata.cover_mime.as_deref().unwrap_or("image/jpeg");
        push_id3_apic_frame(&mut frames, mime, cover);
    }

    if frames.is_empty() {
        return mp3.to_vec();
    }

    let size = encode_synchsafe(frames.len() as u32);
    let mut out = Vec::with_capacity(10 + frames.len() + body.len());
    out.extend_from_slice(b"ID3");
    out.extend_from_slice(&[3, 0, 0]); // ID3v2.3.0, no flags
    out.extend_from_slice(&size);
    out.extend_from_slice(&frames);
    out.extend_from_slice(body);
    out
}

/// Parses basic ID3v2.3 frames (`TIT2`, `TPE1`, `TALB`, `TRCK`, `USLT`, `APIC`).
#[cfg(test)]
pub(crate) fn read_id3v2(mp3: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut result = BTreeMap::new();
    if mp3.len() < 10 || &mp3[0..3] != b"ID3" {
        return result;
    }
    let tag_size = decode_synchsafe(&mp3[6..10]) as usize;
    let end = (10 + tag_size).min(mp3.len());
    let mut pos = 10;
    while pos + 10 <= end {
        let id = &mp3[pos..pos + 4];
        if id == [0, 0, 0, 0] {
            break;
        }
        let frame_size = u32::from_be_bytes(mp3[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 10;
        if pos + frame_size > end {
            break;
        }
        let key = String::from_utf8_lossy(id).into_owned();
        result.insert(key, mp3[pos..pos + frame_size].to_vec());
        pos += frame_size;
    }
    result
}

fn strip_leading_id3v2(bytes: &[u8]) -> &[u8] {
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        let tag_size = decode_synchsafe(&bytes[6..10]) as usize;
        let start = (10 + tag_size).min(bytes.len());
        &bytes[start..]
    } else {
        bytes
    }
}

fn push_id3_frame_header(out: &mut Vec<u8>, id: &[u8; 4], payload_len: usize) {
    out.extend_from_slice(id);
    out.extend_from_slice(&(payload_len as u32).to_be_bytes());
    out.extend_from_slice(&[0, 0]); // flags
}

fn push_id3_text_frame(out: &mut Vec<u8>, id: &[u8; 4], text: &str) {
    let mut payload = Vec::with_capacity(1 + text.len());
    payload.push(3); // UTF-8 encoding
    payload.extend_from_slice(text.as_bytes());
    push_id3_frame_header(out, id, payload.len());
    out.extend_from_slice(&payload);
}

fn push_id3_uslt_frame(out: &mut Vec<u8>, text: &str) {
    let mut payload = Vec::with_capacity(5 + text.len());
    payload.push(3); // UTF-8
    payload.extend_from_slice(b"eng"); // ISO-639-2 language
    payload.push(0); // empty descriptor terminator
    payload.extend_from_slice(text.as_bytes());
    push_id3_frame_header(out, b"USLT", payload.len());
    out.extend_from_slice(&payload);
}

fn push_id3_apic_frame(out: &mut Vec<u8>, mime: &str, image: &[u8]) {
    let mut payload = Vec::with_capacity(mime.len() + 4 + image.len());
    payload.push(0); // ISO-8859-1 MIME
    payload.extend_from_slice(mime.as_bytes());
    payload.push(0); // MIME terminator
    payload.push(3); // Cover (front)
    payload.push(0); // empty description terminator
    payload.extend_from_slice(image);
    push_id3_frame_header(out, b"APIC", payload.len());
    out.extend_from_slice(&payload);
}

/// Builds an Ogg `OpusTags` Vorbis comment packet with `TITLE`, `ARTIST`, `ALBUM`,
/// `TRACKNUMBER`, `LYRICS`, and base64-encoded `METADATA_BLOCK_PICTURE` cover art.
pub(crate) fn build_opus_tags_packet(metadata: &TrackExportMetadata) -> Vec<u8> {
    let mut comments: Vec<String> = Vec::new();
    if !metadata.title.trim().is_empty() {
        comments.push(format!("TITLE={}", metadata.title.trim()));
    }
    for artist in &metadata.artists {
        if !artist.trim().is_empty() {
            comments.push(format!("ARTIST={}", artist.trim()));
        }
    }
    if let Some(album) = &metadata.album
        && !album.trim().is_empty()
    {
        comments.push(format!("ALBUM={}", album.trim()));
    }
    if let Some(track) = metadata.track_number {
        comments.push(format!("TRACKNUMBER={track}"));
    }
    if let Some(lyrics) = &metadata.lyrics {
        let text = lyrics.to_lrc();
        if !text.is_empty() {
            comments.push(format!("LYRICS={text}"));
        }
    }
    if let Some(cover) = &metadata.cover_art
        && !cover.is_empty()
    {
        let mime = metadata.cover_mime.as_deref().unwrap_or("image/jpeg");
        let block = build_flac_picture_block(mime, cover);
        comments.push(format!("METADATA_BLOCK_PICTURE={}", base64_encode(&block)));
    }

    let vendor = b"paint-core";
    let mut packet = Vec::new();
    packet.extend_from_slice(b"OpusTags");
    packet.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    packet.extend_from_slice(vendor);
    packet.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for comment in comments {
        let bytes = comment.as_bytes();
        packet.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        packet.extend_from_slice(bytes);
    }
    packet
}

/// Replaces the `OpusTags` Ogg packet while preserving the audio packets.
/// Returns `opus` unchanged if it does not begin with a valid Ogg `OpusHead` + `OpusTags` pair.
pub(crate) fn embed_opus_tags(opus: &[u8], metadata: &TrackExportMetadata) -> Vec<u8> {
    let Some((head_end, head_serial)) = parse_ogg_page(opus, 0) else {
        return opus.to_vec();
    };
    let Some((first_tags_end, tags_serial)) = parse_ogg_page(opus, head_end) else {
        return opus.to_vec();
    };
    let tags_body = 27 + usize::from(opus[head_end + 26]);
    if tags_serial != head_serial
        || !opus[head_end + tags_body..first_tags_end].starts_with(b"OpusTags")
    {
        return opus.to_vec();
    }
    let tags_sequence = u32::from_le_bytes(opus[head_end + 18..head_end + 22].try_into().unwrap());
    let mut page_start = head_end;
    let mut old_pages = 0u32;
    let tags_end = loop {
        let Some((end, serial)) = parse_ogg_page(opus, page_start) else {
            return opus.to_vec();
        };
        let count = usize::from(opus[page_start + 26]);
        let lacing = &opus[page_start + 27..page_start + 27 + count];
        if serial != head_serial || lacing.is_empty() {
            return opus.to_vec();
        }
        old_pages += 1;
        if let Some(last_segment) = lacing.iter().position(|&size| size < 255) {
            if last_segment + 1 != lacing.len() {
                // Opus requires the comment packet to end its page.
                return opus.to_vec();
            }
            break end;
        }
        page_start = end;
    };
    let packet = build_opus_tags_packet(metadata);
    let mut out = Vec::with_capacity(head_end + packet.len() + (opus.len() - tags_end));
    out.extend_from_slice(&opus[..head_end]);
    let new_pages = append_ogg_packet(&mut out, &packet, head_serial, tags_sequence, 0);
    let sequence_delta = new_pages.wrapping_sub(old_pages);
    if sequence_delta == 0 {
        out.extend_from_slice(&opus[tags_end..]);
        return out;
    }
    let mut offset = tags_end;
    while offset < opus.len() {
        let Some((end, serial)) = parse_ogg_page(opus, offset) else {
            return opus.to_vec();
        };
        let output_start = out.len();
        out.extend_from_slice(&opus[offset..end]);
        if serial == head_serial {
            let page = &mut out[output_start..];
            let sequence = u32::from_le_bytes(page[18..22].try_into().unwrap());
            page[18..22].copy_from_slice(&sequence.wrapping_add(sequence_delta).to_le_bytes());
            update_page_crc(page);
            if page[5] & 0x04 != 0 {
                out.extend_from_slice(&opus[end..]);
                break;
            }
        }
        offset = end;
    }
    out
}

/// Reads Vorbis comments from an `OpusTags` page inside an Ogg Opus stream.
#[cfg(test)]
pub(crate) fn read_opus_tags(opus: &[u8]) -> BTreeMap<String, String> {
    let mut tags = BTreeMap::new();
    let Some((head_end, _)) = parse_ogg_page(opus, 0) else {
        return tags;
    };
    let Some(packet) = read_ogg_page_payload(opus, head_end) else {
        return tags;
    };
    if packet.len() < 16 || &packet[0..8] != b"OpusTags" {
        return tags;
    }
    let vendor_len = u32::from_le_bytes(packet[8..12].try_into().unwrap()) as usize;
    let mut pos = 12 + vendor_len;
    if pos + 4 > packet.len() {
        return tags;
    }
    let count = u32::from_le_bytes(packet[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    for _ in 0..count {
        if pos + 4 > packet.len() {
            break;
        }
        let len = u32::from_le_bytes(packet[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + len > packet.len() {
            break;
        }
        let entry = String::from_utf8_lossy(&packet[pos..pos + len]);
        if let Some((key, value)) = entry.split_once('=') {
            tags.insert(key.to_ascii_uppercase(), value.to_owned());
        }
        pos += len;
    }
    tags
}

fn parse_ogg_page(bytes: &[u8], offset: usize) -> Option<(usize, u32)> {
    if offset + 27 > bytes.len() || &bytes[offset..offset + 4] != b"OggS" {
        return None;
    }
    let serial = u32::from_le_bytes(bytes[offset + 14..offset + 18].try_into().ok()?);
    let seg_count = usize::from(bytes[offset + 26]);
    let seg_table_end = offset + 27 + seg_count;
    if seg_table_end > bytes.len() {
        return None;
    }
    let payload_len: usize = bytes[offset + 27..seg_table_end]
        .iter()
        .map(|&s| usize::from(s))
        .sum();
    let end = seg_table_end + payload_len;
    (end <= bytes.len()).then_some((end, serial))
}

#[cfg(test)]
fn read_ogg_page_payload(bytes: &[u8], offset: usize) -> Option<Vec<u8>> {
    if offset + 27 > bytes.len() || &bytes[offset..offset + 4] != b"OggS" {
        return None;
    }
    let seg_count = usize::from(bytes[offset + 26]);
    let seg_table_end = offset + 27 + seg_count;
    if seg_table_end > bytes.len() {
        return None;
    }
    let payload_len: usize = bytes[offset + 27..seg_table_end]
        .iter()
        .map(|&s| usize::from(s))
        .sum();
    let end = seg_table_end + payload_len;
    (end <= bytes.len()).then(|| bytes[seg_table_end..end].to_vec())
}

fn append_ogg_packet(
    out: &mut Vec<u8>,
    mut payload: &[u8],
    serial: u32,
    sequence: u32,
    initial_flags: u8,
) -> u32 {
    const MAX_PAGE_PAYLOAD: usize = 255 * 255;
    let mut pages = 0u32;
    loop {
        let page_start = out.len();
        let size = payload.len().min(MAX_PAGE_PAYLOAD);
        // A size exactly divisible by 255 needs a zero-length terminating segment.
        let complete = size < MAX_PAGE_PAYLOAD;
        let flags = if pages == 0 { initial_flags } else { 0x01 };
        let granule = if complete { 0 } else { u64::MAX };
        out.extend_from_slice(b"OggS\0");
        out.push(flags);
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&sequence.wrapping_add(pages).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let full_segments = size / 255;
        out.push((full_segments + usize::from(complete)) as u8);
        out.extend(std::iter::repeat_n(255, full_segments));
        if complete {
            out.push((size % 255) as u8);
        }
        out.extend_from_slice(&payload[..size]);
        update_page_crc(&mut out[page_start..]);
        pages += 1;
        if complete {
            return pages;
        }
        payload = &payload[size..];
    }
}

#[cfg(test)]
fn build_ogg_page(payload: &[u8], serial: u32, sequence: u32, header_type: u8) -> Vec<u8> {
    let mut out = Vec::new();
    append_ogg_packet(&mut out, payload, serial, sequence, header_type);
    out
}

fn update_page_crc(page: &mut [u8]) {
    page[22..26].fill(0);
    let crc = ogg_crc32(page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
}

fn ogg_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in bytes {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn build_flac_picture_block(mime: &str, image: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32 + mime.len() + image.len());
    buf.extend_from_slice(&3u32.to_be_bytes()); // Front cover
    buf.extend_from_slice(&(mime.len() as u32).to_be_bytes());
    buf.extend_from_slice(mime.as_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // description len
    buf.extend_from_slice(&0u32.to_be_bytes()); // width
    buf.extend_from_slice(&0u32.to_be_bytes()); // height
    buf.extend_from_slice(&0u32.to_be_bytes()); // color depth
    buf.extend_from_slice(&0u32.to_be_bytes()); // indexed colors
    buf.extend_from_slice(&(image.len() as u32).to_be_bytes());
    buf.extend_from_slice(image);
    buf
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn encode_synchsafe(value: u32) -> [u8; 4] {
    [
        ((value >> 21) & 0x7F) as u8,
        ((value >> 14) & 0x7F) as u8,
        ((value >> 7) & 0x7F) as u8,
        (value & 0x7F) as u8,
    ]
}

fn decode_synchsafe(bytes: &[u8]) -> u32 {
    (u32::from(bytes[0] & 0x7F) << 21)
        | (u32::from(bytes[1] & 0x7F) << 14)
        | (u32::from(bytes[2] & 0x7F) << 7)
        | u32::from(bytes[3] & 0x7F)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LyricLine, SongLyrics};

    #[test]
    fn embeds_and_reads_wav_list_info_tags() {
        const WAV: &[u8] = include_bytes!("../../tests/fixtures/tone.wav");
        let meta = TrackExportMetadata {
            title: "Mi Tono".into(),
            artists: vec!["Artista A".into(), "Artista B".into()],
            album: Some("Pruebas".into()),
            track_number: Some(3),
            ..Default::default()
        };
        let tagged = embed_wav_info(WAV, &meta);
        let tags = read_wav_info(&tagged);
        assert_eq!(tags.get("INAM").map(String::as_str), Some("Mi Tono"));
        assert_eq!(
            tags.get("IART").map(String::as_str),
            Some("Artista A, Artista B")
        );
        assert_eq!(tags.get("IPRD").map(String::as_str), Some("Pruebas"));
        assert_eq!(tags.get("ITRK").map(String::as_str), Some("3"));

        #[cfg(feature = "local-playback")]
        {
            // Verify the resulting WAV is still decodable by rodio.
            let decoder = rodio::Decoder::try_from(std::io::Cursor::new(tagged)).unwrap();
            assert!(decoder.take(64).count() > 0);
        }
    }

    #[test]
    fn embeds_and_reads_id3v2_tags_cover_and_lyrics() {
        let meta = TrackExportMetadata {
            title: "Canción".into(),
            artists: vec!["Uno".into()],
            album: Some("Álbum".into()),
            track_number: Some(2),
            cover_art: Some(vec![0xFF, 0xD8, 0xFF, 0xE0]),
            cover_mime: Some("image/jpeg".into()),
            lyrics: Some(SongLyrics {
                source: None,
                plain_text: Some("Hola".into()),
                lines: vec![LyricLine {
                    start_ms: 1_500,
                    text: "Hola".into(),
                }],
                word_synced_lines: Vec::new(),
                romanized_lines: Vec::new(),
                translated_lines: Vec::new(),
                translation_language: None,
            }),
        };
        let mp3 = embed_id3v2(b"\xFF\xFB\x90\x00frame", &meta);
        let frames = read_id3v2(&mp3);
        assert_eq!(
            std::str::from_utf8(&frames["TIT2"][1..]).unwrap(),
            "Canción"
        );
        assert_eq!(std::str::from_utf8(&frames["TPE1"][1..]).unwrap(), "Uno");
        assert_eq!(std::str::from_utf8(&frames["TALB"][1..]).unwrap(), "Álbum");
        assert_eq!(std::str::from_utf8(&frames["TRCK"][1..]).unwrap(), "2");
        assert!(
            std::str::from_utf8(&frames["USLT"][5..])
                .unwrap()
                .contains("[00:01.50]Hola")
        );
        assert!(frames["APIC"].ends_with(&[0xFF, 0xD8, 0xFF, 0xE0]));
    }

    #[test]
    fn embeds_and_reads_ogg_opus_tags_cover_and_lyrics() {
        let mut opus_head = Vec::new();
        opus_head.extend_from_slice(b"OpusHead");
        opus_head.extend_from_slice(&[1, 2, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        let page0 = build_ogg_page(&opus_head, 0x1234_5678, 0, 2);
        let page1 = build_ogg_page(
            b"OpusTags\x04\x00\x00\x00test\x00\x00\x00\x00",
            0x1234_5678,
            1,
            0,
        );
        let page2 = build_ogg_page(b"audio-frame", 0x1234_5678, 2, 4);
        let mut synthetic = Vec::new();
        synthetic.extend_from_slice(&page0);
        synthetic.extend_from_slice(&page1);
        synthetic.extend_from_slice(&page2);

        let meta = TrackExportMetadata {
            title: "Pista Opus".into(),
            artists: vec!["Artista Opus".into()],
            album: Some("Álbum Opus".into()),
            track_number: Some(4),
            cover_art: Some(vec![0x89, 0x50, 0x4E, 0x47]),
            cover_mime: Some("image/png".into()),
            lyrics: Some(SongLyrics {
                source: None,
                plain_text: Some("Verso".into()),
                lines: vec![LyricLine {
                    start_ms: 2_000,
                    text: "Verso".into(),
                }],
                word_synced_lines: Vec::new(),
                romanized_lines: Vec::new(),
                translated_lines: Vec::new(),
                translation_language: None,
            }),
        };

        let tagged = embed_opus_tags(&synthetic, &meta);
        let tags = read_opus_tags(&tagged);
        assert_eq!(tags.get("TITLE").map(String::as_str), Some("Pista Opus"));
        assert_eq!(tags.get("ARTIST").map(String::as_str), Some("Artista Opus"));
        assert_eq!(tags.get("ALBUM").map(String::as_str), Some("Álbum Opus"));
        assert_eq!(tags.get("TRACKNUMBER").map(String::as_str), Some("4"));
        assert!(tags["LYRICS"].contains("[00:02.00]Verso"));
        assert!(tags.contains_key("METADATA_BLOCK_PICTURE"));

        // Verify the audio page after OpusTags was preserved verbatim.
        let (head_end, _) = parse_ogg_page(&tagged, 0).unwrap();
        let (tags_end, _) = parse_ogg_page(&tagged, head_end).unwrap();
        assert_eq!(&tagged[tags_end..], page2.as_slice());
    }

    #[test]
    fn embeds_and_reads_mp4_itunes_tags_cover_and_lyrics_with_stco_patch() {
        fn box_bytes(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + body.len());
            out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }

        // Minimal stco with one entry pointing to offset 200.
        let mut stco_body = vec![0, 0, 0, 0]; // version + flags
        stco_body.extend_from_slice(&1_u32.to_be_bytes());
        stco_body.extend_from_slice(&200_u32.to_be_bytes());
        let stbl = box_bytes(b"stbl", &box_bytes(b"stco", &stco_body));
        let minf = box_bytes(b"minf", &stbl);
        let mdia = box_bytes(b"mdia", &minf);
        let trak = box_bytes(b"trak", &mdia);
        let moov = box_bytes(b"moov", &trak);
        let ftyp = box_bytes(b"ftyp", b"M4A \0\0\0\0");
        let mdat = box_bytes(b"mdat", b"aac-payload");

        let mut fast_start = Vec::new();
        fast_start.extend_from_slice(&ftyp);
        fast_start.extend_from_slice(&moov);
        fast_start.extend_from_slice(&mdat);

        let meta = TrackExportMetadata {
            title: "Pista M4A".into(),
            artists: vec!["Artista M4A".into()],
            album: Some("Álbum M4A".into()),
            track_number: Some(3),
            cover_art: Some(vec![0xFF, 0xD8, 0xFF, 0xE0]),
            cover_mime: Some("image/jpeg".into()),
            lyrics: Some(SongLyrics {
                source: None,
                plain_text: Some("Letra".into()),
                lines: vec![LyricLine {
                    start_ms: 1_500,
                    text: "Letra".into(),
                }],
                word_synced_lines: Vec::new(),
                romanized_lines: Vec::new(),
                translated_lines: Vec::new(),
                translation_language: None,
            }),
        };

        let tagged = embed_mp4_tags(&fast_start, &meta);
        let delta = (tagged.len() - fast_start.len()) as u32;
        assert!(delta > 0);
        let tags = read_mp4_tags(&tagged);
        assert_eq!(
            tags.get("\u{00a9}nam").map(String::as_str),
            Some("Pista M4A")
        );
        assert_eq!(
            tags.get("\u{00a9}ART").map(String::as_str),
            Some("Artista M4A")
        );
        assert_eq!(
            tags.get("\u{00a9}alb").map(String::as_str),
            Some("Álbum M4A")
        );
        assert_eq!(tags.get("trkn").map(String::as_str), Some("3"));
        assert!(tags["\u{00a9}lyr"].contains("[00:01.50]Letra"));
        assert!(tags.contains_key("covr"));

        // Re-tagging must be idempotent (replaces existing udta).
        let retagged = embed_mp4_tags(&tagged, &meta);
        assert_eq!(retagged.len(), tagged.len());

        // Fast-start stco offset must have shifted by exact moov delta, and mdat preserved.
        let stco_pos = tagged.windows(4).position(|w| w == b"stco").unwrap();
        let entry_offset =
            u32::from_be_bytes(tagged[stco_pos + 12..stco_pos + 16].try_into().unwrap());
        assert_eq!(entry_offset, 200 + delta);
        assert!(tagged.ends_with(&mdat));

        // Trailing-moov MP4 must keep stco offset untouched.
        let mut trailing_moov = Vec::new();
        trailing_moov.extend_from_slice(&ftyp);
        trailing_moov.extend_from_slice(&mdat);
        trailing_moov.extend_from_slice(&moov);
        let tagged_trailing = embed_mp4_tags(&trailing_moov, &meta);
        let stco_pos_t = tagged_trailing
            .windows(4)
            .position(|w| w == b"stco")
            .unwrap();
        let entry_offset_t = u32::from_be_bytes(
            tagged_trailing[stco_pos_t + 12..stco_pos_t + 16]
                .try_into()
                .unwrap(),
        );
        assert_eq!(entry_offset_t, 200);
    }
}

/// Embeds iTunes/MP4 metadata atoms (`©nam`, `©ART`, `©alb`, `trkn`, `©lyr`, `covr`)
/// into an `.m4a` / MP4 buffer without transcoding. Replaces any existing `udta` atom
/// inside `moov` and patches `stco`/`co64` chunk offsets when `moov` precedes `mdat`.
/// Returns the input unchanged if it is not a valid MP4 buffer with a `moov` box.
pub(crate) fn embed_mp4_tags(mp4: &[u8], metadata: &TrackExportMetadata) -> Vec<u8> {
    if mp4.len() < 8 {
        return mp4.to_vec();
    }
    let boxes = parse_mp4_boxes(mp4, 0, mp4.len());
    let Some(moov) = boxes.iter().find(|b| b.kind == *b"moov") else {
        return mp4.to_vec();
    };
    let mdat_start = boxes.iter().find(|b| b.kind == *b"mdat").map(|b| b.start);

    let ilst = build_mp4_ilst(metadata);
    if ilst.is_empty() {
        return mp4.to_vec();
    }
    let udta = build_mp4_udta(&ilst);

    let moov_children = parse_mp4_boxes(mp4, moov.data_start, moov.end);
    let mut new_moov_body = Vec::with_capacity(moov.end - moov.data_start + udta.len());
    for child in moov_children {
        if child.kind != *b"udta" {
            new_moov_body.extend_from_slice(&mp4[child.start..child.end]);
        }
    }
    new_moov_body.extend_from_slice(&udta);

    let mut new_moov = make_mp4_box(b"moov", &new_moov_body);
    let old_moov_len = moov.end - moov.start;
    let delta = new_moov.len() as i128 - old_moov_len as i128;

    // If moov appears before mdat (fast-start), shift chunk offsets inside new_moov.
    if delta != 0 && mdat_start.is_some_and(|mdat| moov.start < mdat) {
        let new_moov_len = new_moov.len();
        patch_mp4_chunk_offsets(&mut new_moov, 8, new_moov_len, delta);
    }

    let mut out = Vec::with_capacity(mp4.len().saturating_add(new_moov.len()));
    out.extend_from_slice(&mp4[..moov.start]);
    out.extend_from_slice(&new_moov);
    out.extend_from_slice(&mp4[moov.end..]);
    out
}

#[cfg(test)]
pub(crate) fn read_mp4_tags(mp4: &[u8]) -> BTreeMap<String, String> {
    let mut tags = BTreeMap::new();
    let boxes = parse_mp4_boxes(mp4, 0, mp4.len());
    let Some(moov) = boxes.iter().find(|b| b.kind == *b"moov") else {
        return tags;
    };
    let Some(udta) = parse_mp4_boxes(mp4, moov.data_start, moov.end)
        .into_iter()
        .find(|b| b.kind == *b"udta")
    else {
        return tags;
    };
    let Some(meta) = parse_mp4_boxes(mp4, udta.data_start, udta.end)
        .into_iter()
        .find(|b| b.kind == *b"meta")
    else {
        return tags;
    };
    // meta is a FullBox (4 bytes version/flags).
    if meta.data_start + 4 > meta.end {
        return tags;
    }
    let Some(ilst) = parse_mp4_boxes(mp4, meta.data_start + 4, meta.end)
        .into_iter()
        .find(|b| b.kind == *b"ilst")
    else {
        return tags;
    };
    for item in parse_mp4_boxes(mp4, ilst.data_start, ilst.end) {
        let Some(data) = parse_mp4_boxes(mp4, item.data_start, item.end)
            .into_iter()
            .find(|b| b.kind == *b"data")
        else {
            continue;
        };
        if data.data_start + 8 > data.end {
            continue;
        }
        let type_flag = u32::from_be_bytes(
            mp4[data.data_start..data.data_start + 4]
                .try_into()
                .unwrap(),
        );
        let payload = &mp4[data.data_start + 8..data.end];
        let key = item.kind.iter().map(|&b| char::from(b)).collect::<String>();
        let value = match item.kind {
            [b't', b'r', b'k', b'n'] if payload.len() >= 4 => {
                u16::from_be_bytes([payload[2], payload[3]]).to_string()
            }
            [b'c', b'o', b'v', b'r'] => format!("<{} bytes>", payload.len()),
            _ if type_flag == 1 => String::from_utf8_lossy(payload).into_owned(),
            _ => format!("<type {type_flag}: {} bytes>", payload.len()),
        };
        tags.insert(key, value);
    }
    tags
}

struct Mp4Box {
    kind: [u8; 4],
    start: usize,
    data_start: usize,
    end: usize,
}

fn parse_mp4_boxes(data: &[u8], start: usize, limit: usize) -> Vec<Mp4Box> {
    let mut boxes = Vec::new();
    let mut pos = start;
    let end_limit = limit.min(data.len());
    while pos + 8 <= end_limit {
        let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as u64;
        let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
        let (header_len, total_size) = match size32 {
            0 => (8_usize, end_limit - pos),
            1 => {
                if pos + 16 > end_limit {
                    break;
                }
                let size64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap());
                if size64 < 16 {
                    break;
                }
                let Ok(len) = usize::try_from(size64) else {
                    break;
                };
                (16, len)
            }
            n if n >= 8 => (8, n as usize),
            _ => break,
        };
        let Some(box_end) = pos.checked_add(total_size) else {
            break;
        };
        if box_end > end_limit {
            break;
        }
        boxes.push(Mp4Box {
            kind,
            start: pos,
            data_start: pos + header_len,
            end: box_end,
        });
        pos = box_end;
    }
    boxes
}

fn make_mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let len = (8 + body.len()) as u32;
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn make_mp4_data_atom(type_indicator: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + payload.len());
    body.extend_from_slice(&type_indicator.to_be_bytes());
    body.extend_from_slice(&0_u32.to_be_bytes()); // locale
    body.extend_from_slice(payload);
    make_mp4_box(b"data", &body)
}

fn build_mp4_ilst(metadata: &TrackExportMetadata) -> Vec<u8> {
    let mut ilst = Vec::new();
    let title = metadata.title.trim();
    if !title.is_empty() {
        ilst.extend_from_slice(&make_mp4_box(
            &[0xA9, b'n', b'a', b'm'],
            &make_mp4_data_atom(1, title.as_bytes()),
        ));
    }
    if !metadata.artists.is_empty() {
        let artists = metadata.artists.join(", ");
        if !artists.trim().is_empty() {
            ilst.extend_from_slice(&make_mp4_box(
                &[0xA9, b'A', b'R', b'T'],
                &make_mp4_data_atom(1, artists.as_bytes()),
            ));
        }
    }
    if let Some(album) = &metadata.album
        && !album.trim().is_empty()
    {
        ilst.extend_from_slice(&make_mp4_box(
            &[0xA9, b'a', b'l', b'b'],
            &make_mp4_data_atom(1, album.trim().as_bytes()),
        ));
    }
    if let Some(track) = metadata.track_number {
        let trk = u16::try_from(track).unwrap_or(u16::MAX).to_be_bytes();
        let trkn_payload = [0, 0, trk[0], trk[1], 0, 0, 0, 0];
        ilst.extend_from_slice(&make_mp4_box(
            b"trkn",
            &make_mp4_data_atom(0, &trkn_payload),
        ));
    }
    if let Some(lyrics) = &metadata.lyrics {
        let text = lyrics.to_lrc();
        if !text.trim().is_empty() {
            ilst.extend_from_slice(&make_mp4_box(
                &[0xA9, b'l', b'y', b'r'],
                &make_mp4_data_atom(1, text.as_bytes()),
            ));
        }
    }
    if let Some(cover) = &metadata.cover_art
        && !cover.is_empty()
    {
        let type_flag = match metadata.cover_mime.as_deref() {
            Some(mime) if mime.to_ascii_lowercase().contains("png") => 14,
            _ => 13,
        };
        ilst.extend_from_slice(&make_mp4_box(
            b"covr",
            &make_mp4_data_atom(type_flag, cover),
        ));
    }
    ilst
}

fn build_mp4_udta(ilst_body: &[u8]) -> Vec<u8> {
    let mut hdlr_body = Vec::with_capacity(25);
    hdlr_body.extend_from_slice(&0_u32.to_be_bytes()); // version + flags
    hdlr_body.extend_from_slice(&0_u32.to_be_bytes()); // pre_defined
    hdlr_body.extend_from_slice(b"mdir");
    hdlr_body.extend_from_slice(b"appl");
    hdlr_body.extend_from_slice(&[0_u8; 9]); // reserved + empty name terminator
    let hdlr = make_mp4_box(b"hdlr", &hdlr_body);
    let ilst = make_mp4_box(b"ilst", ilst_body);

    let mut meta_body = Vec::with_capacity(4 + hdlr.len() + ilst.len());
    meta_body.extend_from_slice(&0_u32.to_be_bytes()); // FullBox version + flags
    meta_body.extend_from_slice(&hdlr);
    meta_body.extend_from_slice(&ilst);
    let meta = make_mp4_box(b"meta", &meta_body);
    make_mp4_box(b"udta", &meta)
}

fn patch_mp4_chunk_offsets(data: &mut [u8], start: usize, end: usize, delta: i128) {
    let boxes = parse_mp4_boxes(data, start, end);
    for b in boxes {
        match &b.kind {
            b"trak" | b"mdia" | b"minf" | b"stbl" => {
                patch_mp4_chunk_offsets(data, b.data_start, b.end, delta);
            }
            b"stco" if b.data_start + 8 <= b.end => {
                let count = u32::from_be_bytes(
                    data[b.data_start + 4..b.data_start + 8].try_into().unwrap(),
                ) as usize;
                let mut offset_pos = b.data_start + 8;
                for _ in 0..count {
                    if offset_pos + 4 > b.end {
                        break;
                    }
                    let old =
                        u32::from_be_bytes(data[offset_pos..offset_pos + 4].try_into().unwrap())
                            as i128;
                    if let Ok(new_val) = u32::try_from(old + delta) {
                        data[offset_pos..offset_pos + 4].copy_from_slice(&new_val.to_be_bytes());
                    }
                    offset_pos += 4;
                }
            }
            b"co64" if b.data_start + 8 <= b.end => {
                let count = u32::from_be_bytes(
                    data[b.data_start + 4..b.data_start + 8].try_into().unwrap(),
                ) as usize;
                let mut offset_pos = b.data_start + 8;
                for _ in 0..count {
                    if offset_pos + 8 > b.end {
                        break;
                    }
                    let old =
                        u64::from_be_bytes(data[offset_pos..offset_pos + 8].try_into().unwrap())
                            as i128;
                    if let Ok(new_val) = u64::try_from(old + delta) {
                        data[offset_pos..offset_pos + 8].copy_from_slice(&new_val.to_be_bytes());
                    }
                    offset_pos += 8;
                }
            }
            _ => {}
        }
    }
}
