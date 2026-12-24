//! 协议编解码共用的有界读取器与写入工具（纯计算，零 IO）。

use crate::ProtoError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldError {
    BadLength,
    InvalidValue,
}

pub(crate) fn field_err(t: u8, len: usize, err: FieldError) -> ProtoError {
    match err {
        FieldError::BadLength => ProtoError::BadLength { ty: t, len },
        FieldError::InvalidValue => ProtoError::InvalidValue(t),
    }
}

pub(crate) fn parse<T>(
    t: u8,
    payload: &[u8],
    f: impl FnOnce(&mut Reader<'_>) -> Result<T, FieldError>,
) -> Result<T, ProtoError> {
    let mut reader = Reader::new(payload);
    let value = f(&mut reader).map_err(|e| field_err(t, payload.len(), e))?;
    if reader.remaining() != 0 {
        return Err(ProtoError::BadLength { ty: t, len: payload.len() });
    }
    Ok(value)
}

pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], FieldError> {
        let end = self.pos.checked_add(n).ok_or(FieldError::BadLength)?;
        if end > self.data.len() {
            return Err(FieldError::BadLength);
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, FieldError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn bool(&mut self) -> Result<bool, FieldError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(FieldError::InvalidValue),
        }
    }

    pub(crate) fn u16(&mut self) -> Result<u16, FieldError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, FieldError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, FieldError> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    pub(crate) fn i32(&mut self) -> Result<i32, FieldError> {
        Ok(self.u32()? as i32)
    }

    pub(crate) fn i16(&mut self) -> Result<i16, FieldError> {
        let b = self.take(2)?;
        Ok(i16::from_be_bytes([b[0], b[1]]))
    }

    pub(crate) fn bytes32(&mut self) -> Result<[u8; 32], FieldError> {
        let b = self.take(32)?;
        let mut out = [0u8; 32];
        out.copy_from_slice(b);
        Ok(out)
    }

    pub(crate) fn string(&mut self) -> Result<String, FieldError> {
        let len = self.u16()? as usize;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| FieldError::InvalidValue)
    }

    /// 读取 u16 数量；每个元素至少占 1 字节，因此数量不能大于剩余字节数。
    pub(crate) fn count(&mut self) -> Result<usize, FieldError> {
        let count = self.u16()? as usize;
        if count > self.remaining() {
            return Err(FieldError::BadLength);
        }
        Ok(count)
    }
}

pub(crate) fn put_bool(out: &mut Vec<u8>, value: bool) {
    out.push(value as u8);
}

pub(crate) fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

pub(crate) fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

pub(crate) fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

pub(crate) fn put_i32(out: &mut Vec<u8>, value: i32) {
    put_u32(out, value as u32);
}

pub(crate) fn put_bytes32(out: &mut Vec<u8>, value: &[u8; 32]) {
    out.extend_from_slice(value);
}

pub(crate) fn put_string(out: &mut Vec<u8>, value: &str) -> Result<(), FieldError> {
    let bytes = value.as_bytes();
    let len = u16::try_from(bytes.len()).map_err(|_| FieldError::BadLength)?;
    put_u16(out, len);
    out.extend_from_slice(bytes);
    Ok(())
}

pub(crate) fn put_count(out: &mut Vec<u8>, count: usize) -> Result<(), FieldError> {
    let count = u16::try_from(count).map_err(|_| FieldError::BadLength)?;
    put_u16(out, count);
    Ok(())
}
