//! Shared varint segment encoding for the Kette compiler and `BitArray`
//! build/match natives.

use bitflags::bitflags;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SegmentKind {
    #[default]
    Integer = 0,
    Float = 1,
    Binary = 2,
    Bitstring = 3,
    Utf8 = 4,
    Utf16 = 5,
    Utf32 = 6,
}

impl SegmentKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Integer),
            1 => Some(Self::Float),
            2 => Some(Self::Binary),
            3 => Some(Self::Bitstring),
            4 => Some(Self::Utf8),
            5 => Some(Self::Utf16),
            6 => Some(Self::Utf32),
            _ => None,
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct SegmentFlags: u8 {
        const CAPTURE = 0x08;
        const SIGNED = 0x10;
        const LITTLE = 0x20;
        const LITERAL = 0x40;
        const FLOAT_LITERAL = 0x80;
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SizeForm {
    #[default]
    Default = 0,
    Literal = 1,
    Arg = 2,
    Capture = 3,
}

impl SizeForm {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Default),
            1 => Some(Self::Literal),
            2 => Some(Self::Arg),
            3 => Some(Self::Capture),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Segment {
    pub kind: SegmentKind,
    pub flags: SegmentFlags,
    pub size_form: SizeForm,
    pub size: u32,
    pub unit: u32,
    pub literal: u64,
}

pub fn write_varint(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

pub fn write_u64(out: &mut Vec<u8>, value: u64) {
    write_varint(out, value as u32);
    write_varint(out, (value >> 32) as u32);
}

pub fn encode(segments: &[Segment]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + segments.len() * 8);
    write_varint(&mut out, segments.len() as u32);
    for segment in segments {
        out.push((segment.kind as u8) | segment.flags.bits());
        write_varint(&mut out, segment.size_form as u32);
        write_varint(&mut out, segment.size);
        write_varint(&mut out, segment.unit);
        if segment
            .flags
            .intersects(SegmentFlags::LITERAL | SegmentFlags::FLOAT_LITERAL)
        {
            write_u64(&mut out, segment.literal);
        }
    }
    out
}

pub struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
    remaining: u32,
}

impl<'a> Decoder<'a> {
    pub fn new(bytes: &'a [u8]) -> Option<Self> {
        let mut decoder = Self {
            bytes,
            pos: 0,
            remaining: 0,
        };
        decoder.remaining = decoder.varint()?;
        Some(decoder)
    }

    pub fn next(&mut self) -> Option<Segment> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let kind_flags = *self.bytes.get(self.pos)?;
        self.pos += 1;
        let kind = SegmentKind::from_u8(kind_flags & 0x07)?;
        let flags = SegmentFlags::from_bits_truncate(kind_flags & !0x07);
        let size_form = u8::try_from(self.varint()?)
            .ok()
            .and_then(SizeForm::from_u8)?;
        let size = self.varint()?;
        let unit = self.varint()?;
        let mut literal = 0;
        if flags.intersects(SegmentFlags::LITERAL | SegmentFlags::FLOAT_LITERAL) {
            let lo = self.varint()? as u64;
            let hi = self.varint()? as u64;
            literal = lo | (hi << 32);
        }
        Some(Segment {
            kind,
            flags,
            size_form,
            size,
            unit,
            literal,
        })
    }

    fn varint(&mut self) -> Option<u32> {
        let mut value = 0u32;
        let mut shift = 0;
        loop {
            let byte = *self.bytes.get(self.pos)?;
            self.pos += 1;
            if shift == 28 && byte & 0xf0 != 0 {
                return None;
            }
            value |= ((byte & 0x7f) as u32) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
        }
    }
}
