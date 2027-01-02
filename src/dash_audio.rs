//! Bounded DASH/FLAC (fMP4) manifest parser, validator, and streaming decoder.
//!
//! Mirrors `grapedjuice/aeri`'s `src/dash.rs` security and parsing limits using the
//! project's existing `quick-xml` parser and Symphonia's `FlacDecoder`.
//! Every address in an MPD manifest and every redirect is validated by the caller's
//! `may_fetch` predicate; URLs are never included in error messages because user sources
//! may embed private tokens.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use reqwest::{Client, StatusCode, Url};
use rodio::{ChannelCount, Sample, SampleRate, Source};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::checksum::Crc16Ansi;
use symphonia::core::codecs::{CODEC_TYPE_FLAC, CodecParameters, Decoder, DecoderOptions};
use symphonia::core::formats::Packet;
use symphonia::core::io::Monitor;
use symphonia::default::codecs::FlacDecoder;
use tokio::sync::Notify;
use tokio::task::JoinSet;

const MAX_SEGMENTS: usize = 4096;
const MAX_ADDRESS_LEN: usize = 4096;
const MAX_NODES: u32 = 50_000;
const MAX_DEPTH: usize = 32;
const MAX_ATTRIBUTES: usize = 64;
const MAX_NAMESPACES: usize = 32;
const MAX_CONSECUTIVE_DAMAGED: u32 = 10;
const MAX_FRAMES_PER_FRAGMENT: usize = 65_536;
const AGREE_SECS: f64 = 2.0;
const NANOS: u128 = 1_000_000_000;

pub(crate) const MAX_INIT_BYTES: usize = 256 * 1024;
pub(crate) const MAX_FRAGMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
const WORKERS: usize = 3;
const AHEAD_SEGMENTS: usize = 4;
const MAX_READY_SEGMENTS: usize = 8;
const STALL_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_TIMEOUT: Duration = Duration::from_secs(20);

/// Parsed static DASH MPD describing a single FLAC-in-fMP4 representation.
/// Intentionally does not implement `Debug` because URLs may contain private tokens.
#[derive(Clone)]
pub(crate) struct DashManifest {
    pub init: Url,
    /// `(start_seconds, url)` pairs ordered by presentation time.
    pub segments: Vec<(f64, Url)>,
    listed_secs: f64,
    last_secs: f64,
    said_secs: Option<f64>,
}

impl DashManifest {
    /// Returns the verified duration agreed upon by the manifest, segment list, and
    /// FLAC `STREAMINFO` total sample count.
    pub(crate) fn duration(&self, track: &DashTrack) -> Result<Duration, String> {
        let mut length = self.listed_secs;
        if let Some(said) = self.said_secs {
            if length > said && length - said < self.last_secs {
                length = said;
            }
            if (length - said).abs() > AGREE_SECS {
                return Err("la duración del manifiesto DASH no coincide con sus segmentos".into());
            }
        }
        if track.total_samples > 0 {
            let whole = track.total_samples as f64 / f64::from(track.rate);
            if (length - whole).abs() > AGREE_SECS {
                return Err("la duración del manifiesto DASH no coincide con el audio FLAC".into());
            }
            length = whole;
        }
        Duration::try_from_secs_f64(length).map_err(|_| "duración DASH inválida".into())
    }
}

/// FLAC stream description extracted from an fMP4 initialization segment.
#[derive(Debug)]
pub(crate) struct DashTrack {
    pub rate: u32,
    pub channels: u16,
    pub bits: u32,
    total_samples: u64,
    max_block_size: u32,
    streaminfo: [u8; 34],
    track_id: u32,
    _timescale: u32,
    default_sample_size: u32,
    base_decode_time: OnceLock<Option<u64>>,
}

/// Byte offsets of verified FLAC frames inside an fMP4 media fragment.
#[derive(Debug)]
pub(crate) struct DashFragment {
    start: Option<u64>,
    frames: Vec<(Range<usize>, u32)>,
    pub samples: u64,
}

impl DashTrack {
    pub(crate) fn from_init(init: &[u8]) -> Result<Self, String> {
        let unread = || "el segmento de inicialización DASH no es válido".to_owned();
        if init.len() > MAX_INIT_BYTES {
            return Err("el segmento de inicialización DASH es demasiado grande".into());
        }
        let moov = find_box_path(init, 0..init.len(), &[b"moov"]).ok_or_else(unread)?;
        let mut found = None;
        let mut encrypted = false;
        for (_, trak) in iter_boxes(init, moov.clone()).filter(|(kind, _)| kind == b"trak") {
            let Some(stsd) =
                find_box_path(init, trak.clone(), &[b"mdia", b"minf", b"stbl", b"stsd"])
            else {
                continue;
            };
            let Some(entry_start) = stsd.start.checked_add(8).filter(|&s| s <= stsd.end) else {
                continue;
            };
            let Some((kind, entry)) = iter_boxes(init, entry_start..stsd.end).next() else {
                continue;
            };
            encrypted |= &kind == b"enca";
            if &kind == b"fLaC" {
                found = Some((trak, entry));
                break;
            }
        }
        if found.is_none() && encrypted {
            return Err("el audio DASH está cifrado".into());
        }
        let (trak, entry) =
            found.ok_or_else(|| "el segmento init DASH no contiene FLAC".to_owned())?;
        let dfla_search = entry
            .start
            .checked_add(28)
            .filter(|&s| s <= entry.end)
            .ok_or_else(unread)?;
        let own = find_box_path(init, dfla_search..entry.end, &[b"dfLa"])
            .and_then(|at| at.start.checked_add(4).and_then(|s| init.get(s..at.end)))
            .ok_or_else(unread)?;
        if !own.first().is_some_and(|kind| kind & 0x7f == 0) || own.get(1..4) != Some(&[0, 0, 34]) {
            return Err(unread());
        }
        let streaminfo: [u8; 34] = own
            .get(4..38)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(unread)?;
        let packed = be64(&streaminfo, 10).ok_or_else(unread)?;
        let rate = (packed >> 44) as u32;
        let channels = ((packed >> 41) & 7) as u16 + 1;
        let bits = ((packed >> 36) & 31) as u32 + 1;
        if rate < 8_000 || !(8..=24).contains(&bits) {
            return Err("formato FLAC DASH no soportado".into());
        }
        let after_times = |at: Range<usize>| {
            let off = if init.get(at.start) == Some(&1) {
                20
            } else {
                12
            };
            be32(&init[at], off)
        };
        let track_id = find_box_path(init, trak.clone(), &[b"tkhd"])
            .and_then(after_times)
            .ok_or_else(unread)?;
        let timescale = find_box_path(init, trak, &[b"mdia", b"mdhd"])
            .and_then(after_times)
            .filter(|t| *t > 0)
            .ok_or_else(unread)?;
        let default_sample_size = find_box_path(init, moov, &[b"mvex"])
            .and_then(|mvex| {
                iter_boxes(init, mvex)
                    .filter(|(kind, _)| kind == b"trex")
                    .map(|(_, at)| &init[at])
                    .find(|b| be32(b, 4) == Some(track_id))
                    .and_then(|b| be32(b, 16))
            })
            .unwrap_or(0);
        Ok(Self {
            rate,
            channels,
            bits,
            total_samples: packed & 0xf_ffff_ffff,
            max_block_size: (u32::from(streaminfo[2]) << 8) | u32::from(streaminfo[3]),
            streaminfo,
            track_id,
            _timescale: timescale,
            default_sample_size,
            base_decode_time: OnceLock::new(),
        })
    }

    fn decoder(&self) -> Result<FlacDecoder, String> {
        let mut params = CodecParameters::new();
        params
            .for_codec(CODEC_TYPE_FLAC)
            .with_extra_data(self.streaminfo.into());
        FlacDecoder::try_new(&params, &DecoderOptions::default()).map_err(|e| e.to_string())
    }

    fn validate_frame_header(&self, data: &[u8]) -> Option<u32> {
        let h = data.get(..4)?;
        if h[0] != 0xff || (h[1] & 0xfe) != 0xf8 || (h[3] & 1) != 0 {
            return None;
        }
        let mut at = 4 + match data.get(4)?.leading_ones() {
            0 => 1,
            n @ 2..=7 => n as usize,
            _ => return None,
        };
        let mut next = || {
            let val = data.get(at).map(|&b| u32::from(b))?;
            at += 1;
            Some(val)
        };
        let block = match h[2] >> 4 {
            1 => 192,
            n @ 2..=5 => 576 << (n - 2),
            6 => next()? + 1,
            7 => ((next()? << 8) | next()?) + 1,
            n @ 8..=15 => 256 << (n - 8),
            _ => return None,
        };
        let rate = match h[2] & 15 {
            0 => self.rate,
            n @ 1..=11 => [
                88_200, 176_400, 192_000, 8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000,
                96_000,
            ][n as usize - 1],
            12 => next()? * 1000,
            13 => (next()? << 8) | next()?,
            14 => ((next()? << 8) | next()?) * 10,
            _ => return None,
        };
        let channels = match h[3] >> 4 {
            n @ 0..=7 => u16::from(n) + 1,
            8..=10 => 2,
            _ => return None,
        };
        let bits = match (h[3] >> 1) & 7 {
            0 => self.bits,
            1 => 8,
            2 => 12,
            4 => 16,
            5 => 20,
            6 => 24,
            _ => return None,
        };
        let kind = (data.get(at + 1)? >> 1) & 63;
        let order = match kind {
            8..=12 => u32::from(kind) - 8,
            32.. => u32::from(kind) - 31,
            _ => 0,
        };
        (order <= block
            && block <= self.max_block_size
            && (rate, channels, bits) == (self.rate, self.channels, self.bits))
            .then_some(block)
    }

    pub(crate) fn parse_fragment(&self, data: &[u8]) -> Result<DashFragment, String> {
        let unread = || "un segmento DASH no es válido".to_owned();
        if data.len() > MAX_FRAGMENT_BYTES {
            return Err("un segmento DASH es demasiado grande".into());
        }
        let mut out = DashFragment {
            start: None,
            frames: Vec::new(),
            samples: 0,
        };
        let mut top = iter_boxes(data, 0..data.len()).peekable();
        let mut end = 0usize;
        while let Some((kind, moof)) = top.next() {
            let here = std::mem::replace(&mut end, moof.end);
            if &kind != b"moof" {
                continue;
            }
            let after = top
                .peek()
                .filter(|(k, _)| k == b"mdat")
                .map(|(_, body)| body.start);
            for (_, traf) in iter_boxes(data, moof).filter(|(k, _)| k == b"traf") {
                let tfhd = find_box_path(data, traf.clone(), &[b"tfhd"])
                    .map(|at| &data[at])
                    .ok_or_else(unread)?;
                if be32(tfhd, 4) != Some(self.track_id) {
                    continue;
                }
                let flags = be32(tfhd, 0).ok_or_else(unread)?;
                let before: usize = [(0x1u32, 8usize), (0x2, 4), (0x8, 4)]
                    .iter()
                    .filter(|(flag, _)| flags & flag != 0)
                    .map(|(_, size)| *size)
                    .sum();
                let default_size = if flags & 0x10 != 0 {
                    be32(tfhd, 8 + before).ok_or_else(unread)?
                } else {
                    self.default_sample_size
                };
                if out.start.is_none()
                    && let Some(tfdt) =
                        find_box_path(data, traf.clone(), &[b"tfdt"]).map(|at| &data[at])
                {
                    out.start = if tfdt.first() == Some(&1) {
                        be64(tfdt, 4)
                    } else {
                        be32(tfdt, 4).map(u64::from)
                    };
                }
                let mut next = after;
                for (_, trun) in iter_boxes(data, traf).filter(|(k, _)| k == b"trun") {
                    let run = &data[trun];
                    let (said, count) = be32(run, 0).zip(be32(run, 4)).ok_or_else(unread)?;
                    if count as usize > MAX_FRAMES_PER_FRAGMENT.saturating_sub(out.frames.len()) {
                        return Err("un segmento DASH tiene demasiados fotogramas".into());
                    }
                    let mut row = 8usize;
                    if said & 0x1 != 0 {
                        let offset = be32(run, row).ok_or_else(unread)? as i32;
                        row += 4;
                        if flags & 0x1 == 0 {
                            next = here.checked_add_signed(offset as isize);
                        }
                    }
                    if said & 0x4 != 0 {
                        row += 4;
                    }
                    let wide = 4 * (said & 0xf00).count_ones() as usize;
                    let size_at =
                        (said & 0x200 != 0).then_some(if said & 0x100 != 0 { 4 } else { 0 });
                    for _ in 0..count {
                        let size = size_at
                            .map_or(Some(default_size), |at| be32(run, row + at))
                            .ok_or_else(unread)?;
                        row += wide;
                        let from = next.ok_or_else(unread)?;
                        let frame_end = from.checked_add(size as usize).ok_or_else(unread)?;
                        let samples = data
                            .get(from..frame_end)
                            .and_then(|f| self.validate_frame_header(f))
                            .ok_or_else(|| {
                                "el segmento DASH no coincide con su init FLAC".to_owned()
                            })?;
                        out.frames.push((from..frame_end, samples));
                        out.samples = out.samples.saturating_add(u64::from(samples));
                        next = Some(frame_end);
                    }
                }
            }
        }
        if out.frames.is_empty() {
            return Err("el segmento DASH no contiene audio".into());
        }
        Ok(out)
    }

    pub(crate) fn note_first(&self, first: &DashFragment) {
        let _ = self.base_decode_time.set(first.start);
    }
}

/// Checks XML simplicity before passing it to `quick-xml` (no DTD, bounded depth/attrs/ns).
fn is_plain_xml(xml: &str) -> bool {
    let b = xml.as_bytes();
    let past = |from: usize, end: &str| Some(from + xml.get(from..)?.find(end)? + end.len());
    let scan_tag = |mut at: usize| {
        let (mut attrs, mut ns) = (0usize, 0usize);
        loop {
            match *b.get(at)? {
                b'>' => return Some((at + 1, attrs, ns)),
                q @ (b'"' | b'\'') => at = past(at + 1, if q == b'"' { "\"" } else { "'" })?,
                c => {
                    attrs += usize::from(c == b'=');
                    ns += usize::from(b[at..].starts_with(b"xmlns"));
                    at += 1;
                }
            }
        }
    };
    let (mut at, mut depth, mut ns_total) = (0usize, 0usize, 0usize);
    while let Some(next) = b[at..].iter().position(|&c| c == b'<') {
        at += next;
        let rest = &b[at..];
        at = if rest.starts_with(b"<!--") {
            let Some(p) = past(at + 4, "-->") else {
                return false;
            };
            p
        } else if rest.starts_with(b"<![CDATA[") {
            let Some(p) = past(at + 9, "]]>") else {
                return false;
            };
            p
        } else if rest.starts_with(b"<!") {
            return false;
        } else if rest.starts_with(b"<?xml ") {
            let Some((p, _, _)) = scan_tag(at) else {
                return false;
            };
            p
        } else if rest.starts_with(b"<?") {
            let Some(p) = past(at + 2, "?>") else {
                return false;
            };
            p
        } else {
            let Some((end, attrs, ns)) = scan_tag(at) else {
                return false;
            };
            ns_total += ns;
            if rest.starts_with(b"</") {
                depth = depth.saturating_sub(1);
            } else if end >= 2 && b[end - 2] != b'/' {
                depth += 1;
            }
            if depth > MAX_DEPTH || attrs > MAX_ATTRIBUTES || ns_total > MAX_NAMESPACES {
                return false;
            }
            end
        };
    }
    true
}

/// Parses an ISO-8601 duration (`PT3M45.5S`) into nanoseconds.
fn parse_iso_duration_nanos(text: &str) -> Option<u64> {
    let (date, time) = text
        .trim()
        .strip_prefix('P')
        .map(|rest| rest.split_once('T').unwrap_or((rest, "")))?;
    let (mut sum, mut any) = (0u64, false);
    for (mut rest, units) in [
        (date, [('Y', 0u64), ('M', 0), ('D', 86_400)]),
        (time, [('H', 3600), ('M', 60), ('S', 1)]),
    ] {
        while !rest.is_empty() {
            let at = rest.find(|c: char| c.is_ascii_alphabetic())?;
            let unit = char::from(rest.as_bytes()[at]);
            let secs = units.iter().find(|(name, _)| *name == unit)?.1;
            let (count, part) = rest[..at].split_once('.').unwrap_or((&rest[..at], ""));
            if count.is_empty()
                || !count
                    .bytes()
                    .chain(part.bytes())
                    .all(|b| b.is_ascii_digit())
                || (unit != 'S' && !part.is_empty())
            {
                return None;
            }
            let count: u64 = count.parse().ok()?;
            if secs == 0 && count > 0 {
                return None;
            }
            let part_ns: u64 = format!("{part:0<9.9}").parse().ok()?;
            sum = sum
                .checked_add(count.checked_mul(secs)?.checked_mul(NANOS as u64)?)?
                .checked_add(part_ns)?;
            any = true;
            rest = &rest[at + 1..];
        }
    }
    any.then_some(sum)
}

enum TemplatePart {
    Text(String),
    Number(usize),
    Time(usize),
}

fn parse_template(
    text: &str,
    id: &str,
    bandwidth: Option<&str>,
) -> Result<Vec<TemplatePart>, String> {
    if text.len().max(id.len()) > MAX_ADDRESS_LEN {
        return Err("plantilla DASH demasiado larga".into());
    }
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('$') {
        parts.push(TemplatePart::Text(before.to_owned()));
        let (name, after) = after
            .split_once('$')
            .ok_or_else(|| "plantilla DASH sin cerrar".to_owned())?;
        rest = after;
        let (name, digits) = match name.split_once('%') {
            None => (name, None),
            Some((name, form)) => {
                let digits = form
                    .strip_prefix('0')
                    .and_then(|f| f.strip_suffix('d'))
                    .and_then(|n| n.parse::<usize>().ok())
                    .filter(|n| (1..=20).contains(n));
                if digits.is_none() {
                    return Err("formato numérico no soportado en plantilla DASH".into());
                }
                (name, digits)
            }
        };
        let wide = digits.unwrap_or(1);
        parts.push(match name {
            "" if digits.is_none() => TemplatePart::Text("$".to_owned()),
            "RepresentationID" if digits.is_none() => TemplatePart::Text(id.to_owned()),
            "Bandwidth" => {
                let bw = bandwidth
                    .unwrap_or_default()
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| "bandwidth DASH inválido".to_owned())?;
                TemplatePart::Text(format!("{bw:0wide$}"))
            }
            "Number" => TemplatePart::Number(wide),
            "Time" => TemplatePart::Time(wide),
            _ => return Err("variable no soportada en plantilla DASH".into()),
        });
        let total_len: usize = parts
            .iter()
            .map(|p| match p {
                TemplatePart::Text(t) => t.len(),
                _ => 1,
            })
            .sum();
        if total_len > MAX_ADDRESS_LEN {
            return Err("dirección DASH demasiado larga".into());
        }
    }
    parts.push(TemplatePart::Text(rest.to_owned()));
    Ok(parts)
}

fn fill_template(parts: &[TemplatePart], number: u64, time: u64) -> String {
    parts
        .iter()
        .map(|part| match part {
            TemplatePart::Text(text) => text.clone(),
            TemplatePart::Number(wide) => format!("{number:0wide$}"),
            TemplatePart::Time(wide) => format!("{time:0wide$}"),
        })
        .collect()
}

#[derive(Default, Clone)]
struct XmlNode {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.name == name)
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |c| c.name == name)
    }

    fn has_xlink_href(&self) -> bool {
        self.attrs
            .iter()
            .any(|(k, _)| k.ends_with(":href") || k == "xlink:href")
            || self.children.iter().any(Self::has_xlink_href)
    }
}

fn local_name(raw: &str) -> &str {
    raw.rsplit_once(':').map_or(raw, |(_, n)| n)
}

fn parse_xml_tree(xml: &str) -> Result<XmlNode, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;
    let mut nodes = 0u32;

    let build_node = |e: &BytesStart<'_>| -> Result<XmlNode, String> {
        let name_bytes = e.name();
        let full_name = name_bytes.as_ref();
        let mut attrs = Vec::new();
        for attr in e.attributes() {
            let attr = attr.map_err(|_| "atributo XML DASH inválido".to_owned())?;
            let key = attr.key.as_ref().to_owned();
            let val = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|_| "valor XML DASH inválido".to_owned())?
                .into_owned();
            attrs.push((key, val));
        }
        Ok(XmlNode {
            name: local_name(full_name).to_owned(),
            attrs,
            text: String::new(),
            children: Vec::new(),
        })
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                nodes += 1;
                if nodes > MAX_NODES || stack.len() >= MAX_DEPTH {
                    return Err("manifiesto DASH demasiado complejo".into());
                }
                stack.push(build_node(&e)?);
            }
            Ok(Event::Empty(e)) => {
                nodes += 1;
                if nodes > MAX_NODES || stack.len() >= MAX_DEPTH {
                    return Err("manifiesto DASH demasiado complejo".into());
                }
                let node = build_node(&e)?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::Text(t)) => {
                if let Some(current) = stack.last_mut() {
                    current
                        .text
                        .push_str(&t.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::End(_)) => {
                let Some(node) = stack.pop() else {
                    return Err("manifiesto DASH mal cerrado".into());
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::DocType(_)) => return Err("DTD no permitido en manifiesto DASH".into()),
            Ok(Event::Eof) => break,
            Err(_) => return Err("no se pudo leer el manifiesto DASH".into()),
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("manifiesto DASH truncado".into());
    }
    root.ok_or_else(|| "manifiesto DASH vacío".to_owned())
}

/// Parses and validates a static DASH MPD manifest, enforcing `may_fetch` on every
/// resolved segment and init URL.
pub(crate) fn parse_manifest(
    xml: &str,
    base_url: &Url,
    may_fetch: &dyn Fn(&Url) -> bool,
) -> Result<DashManifest, String> {
    let xml = xml.trim_start_matches('\u{feff}');
    if !is_plain_xml(xml) {
        return Err("el manifiesto DASH no cumple los límites de seguridad XML".into());
    }
    let mpd = parse_xml_tree(xml)?;
    if mpd.name != "MPD" {
        return Err("el documento no es un manifiesto DASH MPD".into());
    }
    if mpd.attr("type").is_some_and(|t| t != "static") {
        return Err("solo se admiten manifiestos DASH estáticos".into());
    }
    if mpd.has_xlink_href() {
        return Err("no se admiten referencias xlink en manifiestos DASH".into());
    }
    let mut periods = mpd.children_named("Period");
    let period = periods
        .next()
        .ok_or_else(|| "el manifiesto DASH no contiene Period".to_owned())?;
    if periods.next().is_some() {
        return Err("no se admiten múltiples Period en DASH".into());
    }

    let mut best: Option<((u64, u64), &XmlNode, &XmlNode)> = None;
    for set in period.children_named("AdaptationSet") {
        for rep in set.children_named("Representation") {
            let said = |name: &str| rep.attr(name).or_else(|| set.attr(name));
            let is_flac = said("codecs").is_some_and(|c| c.trim().eq_ignore_ascii_case("flac"));
            let is_mp4 =
                said("mimeType").is_none_or(|m| m.trim().eq_ignore_ascii_case("audio/mp4"));
            if !is_flac || !is_mp4 {
                continue;
            }
            let num = |name: &str| {
                said(name)
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0)
            };
            let quality = (num("bandwidth"), num("audioSamplingRate"));
            if best.is_none_or(|(b, ..)| quality > b) {
                best = Some((quality, set, rep));
            }
        }
    }
    let (_, set, rep) = best.ok_or_else(|| "el manifiesto DASH no tiene FLAC en MP4".to_owned())?;
    for node in [rep, set, period, &mpd] {
        if node.child("ContentProtection").is_some() {
            return Err("el audio DASH está cifrado".into());
        }
        if node.child("SegmentBase").is_some() || node.child("SegmentList").is_some() {
            return Err("solo se admite SegmentTemplate en DASH".into());
        }
    }

    let templates: Vec<&XmlNode> = [rep, set, period]
        .into_iter()
        .filter_map(|n| n.child("SegmentTemplate"))
        .collect();
    if templates.is_empty() {
        return Err("el manifiesto DASH no tiene SegmentTemplate".into());
    }
    let said = |name: &str| templates.iter().find_map(|t| t.attr(name));
    let parse_u64 = |v: &str| {
        v.trim()
            .parse::<u64>()
            .map_err(|_| "valor numérico inválido en DASH".to_owned())
    };
    let timescale = said("timescale").map_or(Ok(1), parse_u64)?;
    if !(1..=u64::from(u32::MAX)).contains(&timescale) {
        return Err("timescale inválido en DASH".into());
    }
    let offset = said("presentationTimeOffset").map_or(Ok(0), parse_u64)?;
    let first_num = said("startNumber").map_or(Ok(1), parse_u64)?;
    let time_attr = |node: &XmlNode, name: &str| {
        node.attr(name)
            .map(|d| {
                parse_iso_duration_nanos(d).ok_or_else(|| "duración ISO DASH inválida".to_owned())
            })
            .transpose()
    };
    let total_nanos = match time_attr(period, "duration")? {
        Some(len) => Some(len),
        None => {
            let start = time_attr(period, "start")?.unwrap_or(0);
            let end = time_attr(&mpd, "mediaPresentationDuration")?;
            end.map(|e| {
                e.checked_sub(start)
                    .ok_or_else(|| "Period DASH inválido".to_owned())
            })
            .transpose()?
        }
    };

    let mut times: Vec<(u64, u64)> = Vec::new();
    if let Some(timeline) = templates.iter().find_map(|t| t.child("SegmentTimeline")) {
        let runs: Vec<&XmlNode> = timeline
            .children_named("S")
            .take(MAX_SEGMENTS + 1)
            .collect();
        let mut at = 0u64;
        for (i, run) in runs.iter().enumerate() {
            if run.attr("n").is_some() || run.attr("k").is_some() {
                return Err("numeración DASH no soportada".into());
            }
            let start = run.attr("t").map(parse_u64).transpose()?.unwrap_or(at);
            let each = run
                .attr("d")
                .map(parse_u64)
                .transpose()?
                .filter(|&d| d > 0)
                .ok_or_else(|| "segmento DASH sin duración".to_owned())?;
            if i > 0 && start.abs_diff(at) > timescale / 10 {
                return Err("hueco inesperado en SegmentTimeline DASH".into());
            }
            let repeats: i64 = run
                .attr("r")
                .map_or(Ok(0), |r| r.trim().parse())
                .map_err(|_| "repetición DASH inválida".to_owned())?;
            let (count, end_limit) = if repeats >= 0 {
                (repeats as u64 + 1, u64::MAX)
            } else {
                let end = match runs.get(i + 1) {
                    Some(next) => next.attr("t").map(parse_u64).transpose()?,
                    None => total_nanos.and_then(|ns| {
                        u64::try_from(u128::from(ns) * u128::from(timescale) / NANOS)
                            .ok()?
                            .checked_add(offset)
                    }),
                }
                .filter(|&e| e > start)
                .ok_or_else(|| "no se pudo calcular repetición DASH".to_owned())?;
                ((end - start).div_ceil(each), end)
            };
            if count > (MAX_SEGMENTS - times.len()) as u64 {
                return Err("demasiados segmentos en manifiesto DASH".into());
            }
            at = start;
            for _ in 0..count {
                let until = at
                    .checked_add(each)
                    .ok_or_else(|| "desbordamiento de tiempo DASH".to_owned())?
                    .min(end_limit);
                times.push((at, until - at));
                at = until;
            }
        }
    } else {
        let each = said("duration").map_or(Ok(0), parse_u64)?;
        if each == 0 {
            return Err("el manifiesto DASH no define duración de segmento".into());
        }
        let len_ns =
            total_nanos.ok_or_else(|| "el manifiesto DASH no define duración total".to_owned())?;
        let adjusted = u128::from(len_ns.saturating_sub(1_000_000).max(1));
        let mut count = (adjusted * u128::from(timescale)).div_ceil(u128::from(each) * NANOS);
        if let Some(end_num) = said("endNumber") {
            let end_num = parse_u64(end_num)?;
            let span = end_num
                .checked_sub(first_num)
                .ok_or_else(|| "endNumber inválido en DASH".to_owned())?;
            count = count.min(u128::from(span) + 1);
        }
        if count > MAX_SEGMENTS as u128 {
            return Err("demasiados segmentos en manifiesto DASH".into());
        }
        for i in 0..count as u64 {
            let t = each
                .checked_mul(i)
                .and_then(|v| v.checked_add(offset))
                .ok_or_else(|| "desbordamiento de tiempo DASH".to_owned())?;
            times.push((t, each));
        }
    }

    let (&(start_t, _), &(end_t, last_d)) = times
        .first()
        .zip(times.last())
        .ok_or_else(|| "el manifiesto DASH no contiene segmentos".to_owned())?;

    let mut base = base_url.clone();
    for node in [&mpd, period, set, rep] {
        if let Some(to) = node
            .child("BaseURL")
            .map(|n| n.text.trim())
            .filter(|t| !t.is_empty())
        {
            if to.len() > MAX_ADDRESS_LEN {
                return Err("BaseURL DASH demasiado larga".into());
            }
            base = base
                .join(to)
                .map_err(|_| "BaseURL DASH inválida".to_owned())?;
        }
    }
    let resolve = |to: &str| -> Result<Url, String> {
        let url = base
            .join(to)
            .map_err(|_| "URL de segmento DASH inválida".to_owned())?;
        if url.as_str().len() > MAX_ADDRESS_LEN || !may_fetch(&url) {
            return Err("el manifiesto DASH apunta a una dirección no permitida".into());
        }
        Ok(url)
    };

    let id = rep.attr("id").unwrap_or_default();
    let bandwidth = rep.attr("bandwidth");
    let init_tpl = parse_template(
        said("initialization").ok_or_else(|| "DASH sin plantilla initialization".to_owned())?,
        id,
        bandwidth,
    )?;
    let media_tpl = parse_template(
        said("media").ok_or_else(|| "DASH sin plantilla media".to_owned())?,
        id,
        bandwidth,
    )?;
    if init_tpl.iter().any(|p| !matches!(p, TemplatePart::Text(_))) {
        return Err("initialization DASH no puede variar por segmento".into());
    }
    if times.len() > 1
        && !media_tpl
            .iter()
            .any(|p| !matches!(p, TemplatePart::Text(_)))
    {
        return Err("todos los segmentos DASH apuntan a la misma URL".into());
    }

    let to_secs = |t: u64| t as f64 / timescale as f64;
    let mut segments = Vec::with_capacity(times.len());
    for (i, (t, _)) in times.iter().enumerate() {
        let num = first_num
            .checked_add(i as u64)
            .ok_or_else(|| "número de segmento DASH fuera de rango".to_owned())?;
        segments.push((
            to_secs(t.saturating_sub(start_t)),
            resolve(&fill_template(&media_tpl, num, *t))?,
        ));
    }
    Ok(DashManifest {
        init: resolve(&fill_template(&init_tpl, 0, 0))?,
        segments,
        listed_secs: to_secs(end_t.saturating_sub(start_t)) + to_secs(last_d),
        last_secs: to_secs(last_d),
        said_secs: total_nanos.map(|ns| ns as f64 / NANOS as f64),
    })
}

/// Owning handle for a background DASH/FLAC fragment downloader.
#[derive(Clone)]
pub(crate) struct DashSource {
    owner: Arc<DashOwner>,
}

struct DashOwner(Arc<DashShared>);

impl Drop for DashOwner {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct DashShared {
    track: Arc<DashTrack>,
    duration: Duration,
    local: bool,
    state: Mutex<DashState>,
    available: Condvar,
    work: Notify,
    failed: AtomicBool,
}

struct DashState {
    cancelled: bool,
    failed: bool,
    segments: Vec<(f64, Url)>,
    cursor: usize,
    ready: BTreeMap<usize, Vec<u8>>,
    in_flight: HashSet<usize>,
}

impl DashShared {
    fn cancel(&self) {
        self.state.lock().unwrap().cancelled = true;
        self.available.notify_all();
        self.work.notify_waiters();
    }
}

impl DashSource {
    pub(crate) fn new(
        client: Client,
        manifest: DashManifest,
        track: Arc<DashTrack>,
        duration: Duration,
        local: bool,
    ) -> Self {
        let shared = Arc::new(DashShared {
            track,
            duration,
            local,
            state: Mutex::new(DashState {
                cancelled: false,
                failed: false,
                segments: manifest.segments,
                cursor: 0,
                ready: BTreeMap::new(),
                in_flight: HashSet::new(),
            }),
            available: Condvar::new(),
            work: Notify::new(),
            failed: AtomicBool::new(false),
        });
        let worker_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let mut set = JoinSet::new();
            for _ in 0..WORKERS {
                let s = Arc::clone(&worker_shared);
                let c = client.clone();
                set.spawn(async move { dash_worker(s, c).await });
            }
            while set.join_next().await.is_some() {}
        });
        Self {
            owner: Arc::new(DashOwner(shared)),
        }
    }

    pub(crate) fn duration(&self) -> Duration {
        self.owner.0.duration
    }

    pub(crate) fn cancel(&self) {
        self.owner.0.cancel();
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.owner.0.failed.load(Ordering::Acquire)
    }

    pub(crate) fn open_decoder(&self, at: Duration) -> Result<DashPcmSource, String> {
        let target = at.as_secs_f64();
        let (start_seg, seg_start) = {
            let mut state = self.owner.0.state.lock().unwrap();
            if state.cancelled {
                return Err("stream DASH cancelado".into());
            }
            let idx = state
                .segments
                .partition_point(|(s, _)| *s <= target)
                .saturating_sub(1)
                .min(state.segments.len().saturating_sub(1));
            let start_s = state.segments.get(idx).map_or(0.0, |(s, _)| *s);
            state.cursor = idx;
            self.owner.0.work.notify_waiters();
            (idx, start_s)
        };
        let first_bytes = wait_fragment(&self.owner.0, start_seg)
            .ok_or_else(|| "no se pudo descargar el segmento inicial DASH".to_owned())?;
        let fragment = self.owner.0.track.parse_fragment(&first_bytes)?;
        if start_seg == 0 {
            self.owner.0.track.note_first(&fragment);
        }
        let mut decoder = self.owner.0.track.decoder()?;
        let mut samples = Vec::new();
        decode_fragment_into(&first_bytes, &fragment, &mut decoder, &mut samples)?;
        let channels = ChannelCount::new(self.owner.0.track.channels.max(1))
            .ok_or_else(|| "canales FLAC DASH inválidos".to_owned())?;
        let sample_rate = SampleRate::new(self.owner.0.track.rate)
            .ok_or_else(|| "frecuencia FLAC DASH inválida".to_owned())?;
        let skip_secs = (target - seg_start).max(0.0);
        let skip_samples = ((skip_secs * f64::from(sample_rate.get())).round() as usize)
            .saturating_mul(usize::from(channels.get()));
        let offset = skip_samples.min(samples.len());
        Ok(DashPcmSource {
            shared: Arc::clone(&self.owner.0),
            next_seg: start_seg + 1,
            decoder,
            samples,
            offset,
            channels,
            sample_rate,
            duration: self.owner.0.duration,
        })
    }
}

pub(crate) struct DashPcmSource {
    shared: Arc<DashShared>,
    next_seg: usize,
    decoder: FlacDecoder,
    samples: Vec<Sample>,
    offset: usize,
    channels: ChannelCount,
    sample_rate: SampleRate,
    duration: Duration,
}

impl Iterator for DashPcmSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        while self.offset >= self.samples.len() {
            let idx = self.next_seg;
            {
                let state = self.shared.state.lock().unwrap();
                if idx >= state.segments.len() {
                    return None;
                }
            }
            let bytes = wait_fragment(&self.shared, idx)?;
            self.next_seg += 1;
            self.samples.clear();
            self.offset = 0;
            let fragment = self.shared.track.parse_fragment(&bytes).ok()?;
            decode_fragment_into(&bytes, &fragment, &mut self.decoder, &mut self.samples).ok()?;
        }
        let sample = self.samples[self.offset];
        self.offset += 1;
        Some(sample)
    }
}

impl Source for DashPcmSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        Some(self.duration)
    }
}

fn wait_fragment(shared: &DashShared, idx: usize) -> Option<Vec<u8>> {
    let mut state = shared.state.lock().unwrap();
    state.cursor = state.cursor.min(idx);
    shared.work.notify_waiters();
    loop {
        if state.cancelled || state.failed {
            return None;
        }
        if let Some(bytes) = state.ready.get(&idx).cloned() {
            state.cursor = idx + 1;
            shared.work.notify_waiters();
            return Some(bytes);
        }
        if idx >= state.segments.len() {
            return None;
        }
        let (guard, timeout) = shared.available.wait_timeout(state, WAIT_TIMEOUT).unwrap();
        state = guard;
        if timeout.timed_out() && !state.ready.contains_key(&idx) {
            state.failed = true;
            shared.failed.store(true, Ordering::Release);
            shared.available.notify_all();
            return None;
        }
    }
}

async fn dash_worker(shared: Arc<DashShared>, client: Client) {
    loop {
        let next = {
            let mut state = shared.state.lock().unwrap();
            if state.cancelled || state.failed {
                return;
            }
            let end = (state.cursor + AHEAD_SEGMENTS).min(state.segments.len());
            let wanted = (state.cursor..end)
                .find(|idx| !state.ready.contains_key(idx) && !state.in_flight.contains(idx));
            if let Some(idx) = wanted {
                state.in_flight.insert(idx);
                Some((idx, state.segments[idx].1.clone()))
            } else {
                None
            }
        };
        let Some((idx, url)) = next else {
            shared.work.notified().await;
            continue;
        };
        let result = fetch_bounded(&client, url, MAX_FRAGMENT_BYTES, shared.local).await;
        let mut state = shared.state.lock().unwrap();
        state.in_flight.remove(&idx);
        if state.cancelled {
            return;
        }
        match result {
            Ok(bytes) => {
                state.ready.insert(idx, bytes);
                while state.ready.len() > MAX_READY_SEGMENTS {
                    let cursor = state.cursor;
                    let Some(evict) = state
                        .ready
                        .keys()
                        .copied()
                        .max_by_key(|k| k.abs_diff(cursor))
                    else {
                        break;
                    };
                    if evict == idx {
                        break;
                    }
                    state.ready.remove(&evict);
                }
            }
            Err(_) => {
                state.failed = true;
                shared.failed.store(true, Ordering::Release);
            }
        }
        shared.available.notify_all();
        shared.work.notify_waiters();
    }
}

pub(crate) async fn fetch_bounded(
    client: &Client,
    mut url: Url,
    max_bytes: usize,
    allow_local: bool,
) -> Result<Vec<u8>, String> {
    let mut hops = 0usize;
    let mut resp = loop {
        if !crate::user_sources::may_fetch_url(&url, allow_local) {
            return Err("la dirección DASH no está permitida".into());
        }
        let resp = tokio::time::timeout(STALL_TIMEOUT, client.get(url.clone()).send())
            .await
            .map_err(|_| "tiempo de espera agotado en DASH".to_owned())?
            .map_err(|e| e.without_url().to_string())?;
        if resp.status().is_redirection() && hops < MAX_REDIRECTS {
            let next = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|loc| url.join(loc).ok())
                .ok_or_else(|| "redirección DASH inválida".to_owned())?;
            url = next;
            hops += 1;
            continue;
        }
        break resp;
    };
    if resp.status() != StatusCode::OK {
        return Err(format!("HTTP {}", resp.status()));
    }
    let mut out = Vec::new();
    while let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, resp.chunk())
        .await
        .map_err(|_| "corte de red en DASH".to_owned())?
        .map_err(|e| e.without_url().to_string())?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err("respuesta DASH excede el límite permitido".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn decode_fragment_into(
    data: &[u8],
    fragment: &DashFragment,
    decoder: &mut FlacDecoder,
    out: &mut Vec<Sample>,
) -> Result<(), String> {
    let mut buf: Option<SampleBuffer<Sample>> = None;
    let mut damaged = 0u32;
    let mut ts = 0u64;
    for (range, samples) in &fragment.frames {
        let frame = data
            .get(range.clone())
            .ok_or_else(|| "rango FLAC DASH inválido".to_owned())?;
        if !is_whole_flac_frame(frame) {
            damaged += 1;
            if damaged >= MAX_CONSECUTIVE_DAMAGED {
                return Err("demasiados fotogramas FLAC dañados en DASH".into());
            }
            continue;
        }
        let packet = Packet::new_from_slice(0, ts, u64::from(*samples), frame);
        ts = ts.saturating_add(u64::from(*samples));
        match decoder.decode(&packet) {
            Ok(decoded) if decoded.frames() > 0 => {
                damaged = 0;
                let spec = *decoded.spec();
                let target =
                    buf.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
                if target.capacity() < decoded.capacity() {
                    *target = SampleBuffer::new(decoded.capacity() as u64, spec);
                }
                target.copy_interleaved_ref(decoded);
                out.extend_from_slice(target.samples());
            }
            Ok(_) => {}
            Err(_) => {
                damaged += 1;
                if damaged >= MAX_CONSECUTIVE_DAMAGED {
                    return Err("demasiados errores decodificando FLAC DASH".into());
                }
            }
        }
    }
    Ok(())
}

fn is_whole_flac_frame(frame: &[u8]) -> bool {
    let mut crc = Crc16Ansi::new(0);
    crc.process_buf_bytes(frame);
    crc.crc() == 0
}

fn be32(bytes: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(off..off + 4)?.try_into().ok()?,
    ))
}

fn be64(bytes: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        bytes.get(off..off + 8)?.try_into().ok()?,
    ))
}

fn iter_boxes(bytes: &[u8], within: Range<usize>) -> impl Iterator<Item = ([u8; 4], Range<usize>)> {
    let end_cap = within.end.min(bytes.len());
    let slice = &bytes[..end_cap];
    let mut at = within.start;
    std::iter::from_fn(move || {
        let kind: [u8; 4] = slice.get(at + 4..at + 8)?.try_into().ok()?;
        let (head, size) = match be32(slice, at)? {
            0 => (8usize, slice.len() - at),
            1 => (16usize, usize::try_from(be64(slice, at + 8)?).ok()?),
            n => (8usize, n as usize),
        };
        let end = at
            .checked_add(size)
            .filter(|&e| size >= head && e <= slice.len())?;
        let body = at + head..end;
        at = end;
        Some((kind, body))
    })
}

fn find_box_path(bytes: &[u8], within: Range<usize>, path: &[&[u8; 4]]) -> Option<Range<usize>> {
    path.iter().try_fold(within, |cur, target| {
        iter_boxes(bytes, cur)
            .find(|(kind, _)| kind == *target)
            .map(|(_, body)| body)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso_duration_and_templates() {
        assert_eq!(parse_iso_duration_nanos("PT3M45.5S"), Some(225_500_000_000));
        assert!(parse_iso_duration_nanos("P1M").is_none());
        let parts = parse_template(
            "seg-$RepresentationID$-$Number%04d$.m4s",
            "flac",
            Some("960"),
        )
        .unwrap();
        assert_eq!(fill_template(&parts, 7, 0), "seg-flac-0007.m4s");
    }

    #[test]
    fn parses_valid_static_flac_mpd_and_enforces_security_limits() {
        let mpd = r#"<?xml version="1.0"?>
<MPD type="static" mediaPresentationDuration="PT12S">
  <Period>
    <AdaptationSet mimeType="audio/mp4" codecs="flac">
      <Representation id="1" bandwidth="1000000" audioSamplingRate="48000">
        <SegmentTemplate timescale="1000" duration="4000" startNumber="1"
            initialization="init.mp4" media="seg-$Number$.m4s" />
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let base = Url::parse("https://cdn.example.com/track/manifest.mpd").unwrap();
        let parsed = parse_manifest(mpd, &base, &|u| u.scheme() == "https").expect("valid MPD");
        assert_eq!(
            parsed.init.as_str(),
            "https://cdn.example.com/track/init.mp4"
        );
        assert_eq!(parsed.segments.len(), 3);
        assert_eq!(
            parsed.segments[2].1.as_str(),
            "https://cdn.example.com/track/seg-3.m4s"
        );

        // Rejects DTD, dynamic live MPD, ContentProtection, and forbidden segment hosts.
        assert!(parse_manifest("<!DOCTYPE foo><MPD/>", &base, &|_| true).is_err());
        assert!(parse_manifest(&mpd.replace("static", "dynamic"), &base, &|_| true).is_err());
        assert!(
            parse_manifest(
                &mpd.replace("<Representation", "<ContentProtection/><Representation"),
                &base,
                &|_| true
            )
            .is_err()
        );
        assert!(parse_manifest(mpd, &base, &|_| false).is_err());
    }

    #[test]
    fn parses_minimal_flac_init_segment_box_tree() {
        fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }
        let mut streaminfo = [0u8; 34];
        streaminfo[2..4].copy_from_slice(&4096u16.to_be_bytes());
        // 48000 Hz, stereo (2 ch = 1), 24-bit (= 23), 96000 total samples.
        let packed: u64 = (48_000u64 << 44) | (1u64 << 41) | (23u64 << 36) | 96_000u64;
        streaminfo[10..18].copy_from_slice(&packed.to_be_bytes());
        let mut dfla_body = vec![0, 0, 0, 0, 0x80, 0, 0, 34];
        dfla_body.extend_from_slice(&streaminfo);
        let mut flac_body = vec![0u8; 28];
        flac_body.extend_from_slice(&mp4_box(b"dfLa", &dfla_body));
        let mut stsd_body = vec![0u8; 8];
        stsd_body.extend_from_slice(&mp4_box(b"fLaC", &flac_body));
        let stbl = mp4_box(b"stbl", &mp4_box(b"stsd", &stsd_body));
        let minf = mp4_box(b"minf", &stbl);
        let mut mdhd = vec![0u8; 20];
        mdhd[12..16].copy_from_slice(&48_000u32.to_be_bytes());
        let mdia = mp4_box(b"mdia", &[mp4_box(b"mdhd", &mdhd), minf].concat());
        let mut tkhd = vec![0u8; 20];
        tkhd[12..16].copy_from_slice(&1u32.to_be_bytes());
        let trak = mp4_box(b"trak", &[mp4_box(b"tkhd", &tkhd), mdia].concat());
        let moov = mp4_box(b"moov", &trak);
        let track = DashTrack::from_init(&moov).expect("valid fLaC init");
        assert_eq!((track.rate, track.channels, track.bits), (48_000, 2, 24));
        assert_eq!(track.total_samples, 96_000);
        assert_eq!(track.track_id, 1);
    }
}
