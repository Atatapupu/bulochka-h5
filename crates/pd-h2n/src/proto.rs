use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("truncated varint at offset {0}")]
    TruncatedVarint(usize),
    #[error("varint overflow (> 10 bytes) at offset {0}")]
    VarintOverflow(usize),
    #[error("invalid field number 0 at offset {0}")]
    ZeroFieldNumber(usize),
    #[error("unsupported wire type {wire_type} at offset {offset}")]
    UnsupportedWireType { wire_type: u8, offset: usize },
    #[error("truncated fixed32 at offset {0}")]
    TruncatedFixed32(usize),
    #[error("truncated fixed64 at offset {0}")]
    TruncatedFixed64(usize),
    #[error("truncated length-delimited payload (need {need}, remain {remain}) at offset {offset}")]
    TruncatedLengthDelimited {
        need: usize,
        remain: usize,
        offset: usize,
    },
    #[error("invalid UTF-8 string in field f{field}: {source}")]
    InvalidUtf8 {
        field: u32,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("missing required field f{0}")]
    MissingField(u32),
    #[error("maximum protobuf nesting depth ({0}) exceeded")]
    MaxNestDepthExceeded(usize),
}

pub const MAX_NEST_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireType {
    Varint = 0,
    Fixed64 = 1,
    LengthDelimited = 2,
    StartGroup = 3,
    EndGroup = 4,
    Fixed32 = 5,
}

#[derive(Debug, Clone, Copy)]
pub enum WireValue<'a> {
    Varint(u64),
    Fixed64(u64),
    LengthDelimited(&'a [u8]),
    Fixed32(u32),
}

#[derive(Debug, Clone, Copy)]
pub struct ProtoField<'a> {
    pub field_number: u32,
    pub value: WireValue<'a>,
}

impl<'a> ProtoField<'a> {
    #[inline]
    pub fn as_u64(&self) -> Option<u64> {
        match self.value {
            WireValue::Varint(v) => Some(v),
            WireValue::Fixed64(v) => Some(v),
            WireValue::Fixed32(v) => Some(v as u64),
            WireValue::LengthDelimited(_) => None,
        }
    }

    /// Reads protobuf-net `int32` / `int64` (standard two's-complement 64-bit varint).
    #[inline]
    pub fn as_i64(&self) -> Option<i64> {
        match self.value {
            WireValue::Varint(v) => Some(v as i64),
            WireValue::Fixed64(v) => Some(v as i64),
            WireValue::Fixed32(v) => Some(v as i32 as i64),
            WireValue::LengthDelimited(_) => None,
        }
    }

    #[inline]
    pub fn as_i32(&self) -> Option<i32> {
        self.as_i64().map(|v| v as i32)
    }

    #[inline]
    pub fn as_u32(&self) -> Option<u32> {
        self.as_u64().map(|v| v as u32)
    }

    /// Reads ZigZag-encoded `sint32`.
    #[inline]
    pub fn as_sint32(&self) -> Option<i32> {
        match self.value {
            WireValue::Varint(v) => {
                let n = v as u32;
                Some(((n >> 1) as i32) ^ (-((n & 1) as i32)))
            }
            _ => None,
        }
    }

    /// Reads ZigZag-encoded `sint64`.
    #[inline]
    pub fn as_sint64(&self) -> Option<i64> {
        match self.value {
            WireValue::Varint(v) => Some(((v >> 1) as i64) ^ (-((v & 1) as i64))),
            _ => None,
        }
    }

    #[inline]
    pub fn as_bool(&self) -> Option<bool> {
        match self.value {
            WireValue::Varint(v) => Some(v != 0),
            _ => None,
        }
    }

    #[inline]
    pub fn as_f64(&self) -> Option<f64> {
        match self.value {
            WireValue::Fixed64(bits) => Some(f64::from_bits(bits)),
            WireValue::Fixed32(bits) => Some(f32::from_bits(bits) as f64),
            WireValue::Varint(v) => Some((v as i64) as f64),
            WireValue::LengthDelimited(_) => None,
        }
    }

    #[inline]
    pub fn as_f32(&self) -> Option<f32> {
        match self.value {
            WireValue::Fixed32(bits) => Some(f32::from_bits(bits)),
            WireValue::Fixed64(bits) => Some(f64::from_bits(bits) as f32),
            WireValue::Varint(v) => Some((v as i64) as f32),
            WireValue::LengthDelimited(_) => None,
        }
    }

    #[inline]
    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match self.value {
            WireValue::LengthDelimited(b) => Some(b),
            _ => None,
        }
    }

    /// Strict schema-driven UTF-8 decoding (never confused with submessages).
    pub fn as_str(&self) -> Result<&'a str, ProtoError> {
        let bytes = self
            .as_bytes()
            .ok_or(ProtoError::MissingField(self.field_number))?;
        std::str::from_utf8(bytes).map_err(|e| ProtoError::InvalidUtf8 {
            field: self.field_number,
            source: e,
        })
    }

    /// Lossy UTF-8 string helper for display strings where non-UTF8 bytes shouldn't abort import.
    pub fn as_string_lossy(&self) -> Option<String> {
        self.as_bytes().map(|b| String::from_utf8_lossy(b).into_owned())
    }

    /// Parse a length-delimited field as a nested protobuf message.
    pub fn as_message(&self) -> Result<ProtoMessage<'a>, ProtoError> {
        self.as_message_with_depth(0)
    }

    /// Parse a length-delimited field as a nested protobuf message with an explicit depth guard.
    pub fn as_message_with_depth(&self, depth: usize) -> Result<ProtoMessage<'a>, ProtoError> {
        if depth > MAX_NEST_DEPTH {
            return Err(ProtoError::MaxNestDepthExceeded(depth));
        }
        let bytes = self
            .as_bytes()
            .ok_or(ProtoError::MissingField(self.field_number))?;
        ProtoMessage::parse_with_depth(bytes, depth)
    }
}

/// Zero-copy protobuf-net wire reader over a byte slice.
pub struct ProtoReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    #[inline]
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    pub fn is_eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    #[inline]
    pub fn position(&self) -> usize {
        self.pos
    }

    #[inline]
    pub fn read_varint(&mut self) -> Result<u64, ProtoError> {
        let start = self.pos;
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        while self.pos < self.buf.len() {
            let byte = self.buf[self.pos];
            self.pos += 1;
            if shift == 63 && byte > 1 {
                return Err(ProtoError::VarintOverflow(start));
            }
            result |= ((byte & 0x7F) as u64) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= 70 {
                return Err(ProtoError::VarintOverflow(start));
            }
        }
        Err(ProtoError::TruncatedVarint(start))
    }

    #[inline]
    pub fn read_fixed32(&mut self) -> Result<u32, ProtoError> {
        if self.pos + 4 > self.buf.len() {
            return Err(ProtoError::TruncatedFixed32(self.pos));
        }
        let arr: [u8; 4] = self.buf[self.pos..self.pos + 4].try_into().unwrap();
        self.pos += 4;
        Ok(u32::from_le_bytes(arr))
    }

    #[inline]
    pub fn read_fixed64(&mut self) -> Result<u64, ProtoError> {
        if self.pos + 8 > self.buf.len() {
            return Err(ProtoError::TruncatedFixed64(self.pos));
        }
        let arr: [u8; 8] = self.buf[self.pos..self.pos + 8].try_into().unwrap();
        self.pos += 8;
        Ok(u64::from_le_bytes(arr))
    }

    /// Reads the next tag/value pair. Supports protobuf-net groups (wire 3/4) by capturing raw group bytes.
    pub fn next_field(&mut self) -> Result<Option<ProtoField<'a>>, ProtoError> {
        if self.pos >= self.buf.len() {
            return Ok(None);
        }
        let tag_offset = self.pos;
        let tag = self.read_varint()?;
        let field_number = (tag >> 3) as u32;
        let wire = (tag & 0x7) as u8;
        if field_number == 0 {
            return Err(ProtoError::ZeroFieldNumber(tag_offset));
        }
        let value = match wire {
            0 => WireValue::Varint(self.read_varint()?),
            1 => WireValue::Fixed64(self.read_fixed64()?),
            2 => {
                let len_raw = self.read_varint()?;
                let len = usize::try_from(len_raw).map_err(|_| {
                    ProtoError::TruncatedLengthDelimited {
                        need: usize::MAX,
                        remain: self.buf.len() - self.pos,
                        offset: self.pos,
                    }
                })?;
                let remain = self.buf.len() - self.pos;
                if len > remain {
                    return Err(ProtoError::TruncatedLengthDelimited {
                        need: len,
                        remain,
                        offset: self.pos,
                    });
                }
                let slice = &self.buf[self.pos..self.pos + len];
                self.pos += len;
                WireValue::LengthDelimited(slice)
            }
            3 => {
                // protobuf-net occasionally uses StartGroup(3)..EndGroup(4) for legacy submessages.
                let group_start = self.pos;
                let mut depth = 1usize;
                while depth > 0 {
                    if self.pos >= self.buf.len() {
                        return Err(ProtoError::TruncatedVarint(self.pos));
                    }
                    let inner_tag_off = self.pos;
                    let inner_tag = self.read_varint()?;
                    let inner_wire = (inner_tag & 7) as u8;
                    let inner_field = (inner_tag >> 3) as u32;
                    if inner_field == 0 {
                        return Err(ProtoError::ZeroFieldNumber(inner_tag_off));
                    }
                    match inner_wire {
                        0 => {
                            self.read_varint()?;
                        }
                        1 => {
                            self.read_fixed64()?;
                        }
                        2 => {
                            let l_raw = self.read_varint()?;
                            let l = usize::try_from(l_raw).map_err(|_| {
                                ProtoError::TruncatedLengthDelimited {
                                    need: usize::MAX,
                                    remain: self.buf.len() - self.pos,
                                    offset: self.pos,
                                }
                            })?;
                            if l > self.buf.len() - self.pos {
                                return Err(ProtoError::TruncatedLengthDelimited {
                                    need: l,
                                    remain: self.buf.len() - self.pos,
                                    offset: self.pos,
                                });
                            }
                            self.pos += l;
                        }
                        3 => {
                            depth += 1;
                            if depth > MAX_NEST_DEPTH {
                                return Err(ProtoError::MaxNestDepthExceeded(depth));
                            }
                        }
                        4 => {
                            depth -= 1;
                            if depth == 0 {
                                let slice = &self.buf[group_start..inner_tag_off];
                                return Ok(Some(ProtoField {
                                    field_number,
                                    value: WireValue::LengthDelimited(slice),
                                }));
                            }
                        }
                        5 => {
                            self.read_fixed32()?;
                        }
                        other => {
                            return Err(ProtoError::UnsupportedWireType {
                                wire_type: other,
                                offset: inner_tag_off,
                            });
                        }
                    }
                }
                unreachable!()
            }
            5 => WireValue::Fixed32(self.read_fixed32()?),
            other => {
                return Err(ProtoError::UnsupportedWireType {
                    wire_type: other,
                    offset: tag_offset,
                });
            }
        };
        Ok(Some(ProtoField {
            field_number,
            value,
        }))
    }
}

/// Parses all top-level fields of a protobuf message buffer.
pub fn parse_fields(buf: &[u8]) -> Result<Vec<ProtoField<'_>>, ProtoError> {
    let mut reader = ProtoReader::new(buf);
    let mut fields = Vec::new();
    while let Some(field) = reader.next_field()? {
        fields.push(field);
    }
    Ok(fields)
}

/// Parses a packed repeated varint byte slice (e.g. `packed=true` int32/bool arrays).
pub fn parse_packed_varints(buf: &[u8]) -> Result<Vec<u64>, ProtoError> {
    let mut reader = ProtoReader::new(buf);
    let mut out = Vec::new();
    while !reader.is_eof() {
        out.push(reader.read_varint()?);
    }
    Ok(out)
}

/// Parses a packed repeated `fixed64`/`double` slice.
pub fn parse_packed_f64(buf: &[u8]) -> Result<Vec<f64>, ProtoError> {
    let mut reader = ProtoReader::new(buf);
    let mut out = Vec::with_capacity(buf.len() / 8);
    while !reader.is_eof() {
        out.push(f64::from_bits(reader.read_fixed64()?));
    }
    Ok(out)
}

/// Parsed protobuf message providing ergonomic, protobuf-net-aware accessors
/// (explicit default 0 / false handling since protobuf-net omits zero/default values).
#[derive(Debug, Clone)]
pub struct ProtoMessage<'a> {
    pub fields: Vec<ProtoField<'a>>,
}

impl<'a> ProtoMessage<'a> {
    pub fn parse(buf: &'a [u8]) -> Result<Self, ProtoError> {
        Self::parse_with_depth(buf, 0)
    }

    pub fn parse_with_depth(buf: &'a [u8], depth: usize) -> Result<Self, ProtoError> {
        if depth > MAX_NEST_DEPTH {
            return Err(ProtoError::MaxNestDepthExceeded(depth));
        }
        Ok(Self {
            fields: parse_fields(buf)?,
        })
    }

    /// Last occurrence of field `num` (protobuf standard for scalar fields).
    #[inline]
    pub fn get(&self, num: u32) -> Option<&ProtoField<'a>> {
        self.fields.iter().rev().find(|f| f.field_number == num)
    }

    /// First occurrence of field `num`.
    #[inline]
    pub fn first(&self, num: u32) -> Option<&ProtoField<'a>> {
        self.fields.iter().find(|f| f.field_number == num)
    }

    /// Iterator over all repeated occurrences of field `num` in wire order.
    #[inline]
    pub fn all(&self, num: u32) -> impl Iterator<Item = &ProtoField<'a>> {
        self.fields.iter().filter(move |f| f.field_number == num)
    }

    #[inline]
    pub fn has(&self, num: u32) -> bool {
        self.fields.iter().any(|f| f.field_number == num)
    }

    /// Optional `i32`.
    #[inline]
    pub fn i32_opt(&self, num: u32) -> Option<i32> {
        self.get(num).and_then(|f| f.as_i32())
    }

    /// `i32` with explicit protobuf-net default `0`.
    #[inline]
    pub fn i32_or_zero(&self, num: u32) -> i32 {
        self.i32_opt(num).unwrap_or(0)
    }

    /// Optional `u64`.
    #[inline]
    pub fn u64_opt(&self, num: u32) -> Option<u64> {
        self.get(num).and_then(|f| f.as_u64())
    }

    /// `bool` with explicit protobuf-net default `false`.
    #[inline]
    pub fn bool_or_false(&self, num: u32) -> bool {
        self.get(num).and_then(|f| f.as_bool()).unwrap_or(false)
    }

    #[inline]
    pub fn bool_opt(&self, num: u32) -> Option<bool> {
        self.get(num).and_then(|f| f.as_bool())
    }

    #[inline]
    pub fn f64_opt(&self, num: u32) -> Option<f64> {
        self.get(num).and_then(|f| f.as_f64())
    }

    #[inline]
    pub fn f64_or_zero(&self, num: u32) -> f64 {
        self.f64_opt(num).unwrap_or(0.0)
    }

    #[inline]
    pub fn string_opt(&self, num: u32) -> Option<String> {
        self.get(num).and_then(|f| f.as_string_lossy())
    }

    #[inline]
    pub fn bytes_opt(&self, num: u32) -> Option<&'a [u8]> {
        self.get(num).and_then(|f| f.as_bytes())
    }

    /// Decodes a repeated `int32` field supporting both unpacked and packed wire representations.
    pub fn repeated_i32(&self, num: u32) -> Vec<i32> {
        let mut out = Vec::new();
        for f in self.all(num) {
            match f.value {
                WireValue::Varint(v) => out.push(v as i64 as i32),
                WireValue::LengthDelimited(b) => {
                    if let Ok(vals) = parse_packed_varints(b) {
                        out.extend(vals.into_iter().map(|v| v as i64 as i32));
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Decodes a repeated `bool` field supporting both unpacked and packed representations.
    pub fn repeated_bool(&self, num: u32) -> Vec<bool> {
        let mut out = Vec::new();
        for f in self.all(num) {
            match f.value {
                WireValue::Varint(v) => out.push(v != 0),
                WireValue::LengthDelimited(b) => {
                    if let Ok(vals) = parse_packed_varints(b) {
                        out.extend(vals.into_iter().map(|v| v != 0));
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Parses a nested protobuf-net submessage at field `num` if present.
    pub fn submessage(&self, num: u32) -> Result<Option<ProtoMessage<'a>>, ProtoError> {
        self.submessage_with_depth(num, 0)
    }

    /// Parses a nested protobuf-net submessage at field `num` with an explicit depth guard.
    pub fn submessage_with_depth(
        &self,
        num: u32,
        depth: usize,
    ) -> Result<Option<ProtoMessage<'a>>, ProtoError> {
        match self.get(num) {
            Some(f) => Ok(Some(f.as_message_with_depth(depth + 1)?)),
            None => Ok(None),
        }
    }

    /// Decodes a protobuf-net `System.Guid` (encoded as `{ f1: fixed64 lo, f2: fixed64 hi }`).
    pub fn guid_opt(&self, num: u32) -> Option<String> {
        let sub = self.submessage(num).ok()??;
        let lo = sub.get(1)?.as_u64()?;
        let hi = sub.get(2)?.as_u64()?;
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&lo.to_le_bytes());
        b[8..].copy_from_slice(&hi.to_le_bytes());
        // .NET Guid layout: Data1(u32 LE), Data2(u16 LE), Data3(u16 LE), Data4(8 bytes BE)
        let d1 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let d2 = u16::from_le_bytes([b[4], b[5]]);
        let d3 = u16::from_le_bytes([b[6], b[7]]);
        Some(format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            d1, d2, d3, b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
        ))
    }
}
