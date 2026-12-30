//! Optional byte hints from a complete, top-level MP4 segment index in the prefix.

use std::time::Duration;

pub(super) struct SegmentIndex {
    timescale: u32,
    segments: Vec<Segment>,
}

struct Segment {
    end_ticks: u64,
    media_offset: Option<usize>,
}

impl SegmentIndex {
    pub(super) fn parse(mut prefix: &[u8], length: usize) -> Option<Self> {
        let mut offset = 0usize;
        while !prefix.is_empty() {
            let mut header = prefix;
            let size = u32::from_be_bytes(take(&mut header)?);
            let kind = take::<4>(&mut header)?;
            let size = match size {
                // A zero-length atom consumes the rest of the resource.
                0 => length.checked_sub(offset)?,
                1 => usize::try_from(u64::from_be_bytes(take(&mut header)?)).ok()?,
                size => usize::try_from(size).ok()?,
            };
            let header_size = prefix.len() - header.len();
            if size < header_size {
                return None;
            }
            let atom = prefix.get(header_size..size)?;
            offset = offset.checked_add(size)?;
            if &kind == b"sidx"
                && let Some(index) = Self::from_atom(atom, offset, length)
            {
                return Some(index);
            }
            prefix = &prefix[size..];
        }
        None
    }

    fn from_atom(mut data: &[u8], end: usize, length: usize) -> Option<Self> {
        let [version, ..] = take::<4>(&mut data)?;
        take::<4>(&mut data)?; // Reference track ID.
        let timescale = u32::from_be_bytes(take(&mut data)?);
        if timescale == 0 {
            return None;
        }

        // The requested position is relative to the start of this indexed media.
        // Each reference's duration is enough to determine its relative interval.
        let first_offset = match version {
            0 => {
                take::<4>(&mut data)?; // Earliest presentation timestamp.
                u64::from(u32::from_be_bytes(take(&mut data)?))
            }
            1 => {
                take::<8>(&mut data)?;
                u64::from_be_bytes(take(&mut data)?)
            }
            _ => return None,
        };

        let mut offset = end.checked_add(usize::try_from(first_offset).ok()?)?;
        take::<2>(&mut data)?; // Reserved.
        let count = usize::from(u16::from_be_bytes(take(&mut data)?));
        if count == 0 || data.len() != count * 12 {
            return None;
        }

        let mut segments = Vec::with_capacity(count);
        let mut end_ticks = 0u64;
        for _ in 0..count {
            let reference = u32::from_be_bytes(take(&mut data)?);
            let duration = u32::from_be_bytes(take(&mut data)?);
            take::<4>(&mut data)?; // Stream access point flags and timestamp.
            let size = usize::try_from(reference & 0x7fff_ffff).ok()?;
            if size == 0 || duration == 0 {
                return None;
            }
            end_ticks = end_ticks.checked_add(u64::from(duration))?;
            let media_offset = (reference >> 31 == 0).then_some(offset);
            offset = offset.checked_add(size)?;
            if offset > length {
                return None;
            }
            segments.push(Segment {
                end_ticks,
                media_offset,
            });
        }
        Some(Self {
            timescale,
            segments,
        })
    }

    pub(super) fn offset_at(&self, position: Duration) -> Option<usize> {
        let ticks = position.as_nanos() * u128::from(self.timescale) / 1_000_000_000;
        let ticks = u64::try_from(ticks).ok()?;
        let segment = self
            .segments
            .partition_point(|segment| segment.end_ticks <= ticks);
        self.segments.get(segment)?.media_offset
    }
}

fn take<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
    let (head, tail) = data.split_first_chunk()?;
    *data = tail;
    Some(*head)
}
