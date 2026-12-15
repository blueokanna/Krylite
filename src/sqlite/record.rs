use alloc::{string::String, vec::Vec};

use super::take_varint;
use crate::{Error, Result, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SqliteValue<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(&'a [u8], TextEncoding),
    Blob(&'a [u8]),
}

impl SqliteValue<'_> {
    pub fn to_owned(self) -> Result<Value> {
        Ok(match self {
            Self::Null => Value::Null,
            Self::Integer(value) => Value::Integer(value),
            Self::Real(value) => Value::Real(value),
            Self::Text(bytes, encoding) => Value::Text(text(bytes, encoding)?),
            Self::Blob(bytes) => {
                let mut blob = Vec::new();
                blob.try_reserve_exact(bytes.len())
                    .map_err(|_| Error::OutOfMemory)?;
                blob.extend_from_slice(bytes);
                Value::Blob(blob)
            }
        })
    }
}

pub(crate) fn text(bytes: &[u8], encoding: TextEncoding) -> Result<String> {
    let mut result = String::new();
    if encoding == TextEncoding::Utf8 {
        let text = core::str::from_utf8(bytes).map_err(|_| Error::InvalidValue)?;
        result
            .try_reserve_exact(text.len())
            .map_err(|_| Error::OutOfMemory)?;
        result.push_str(text);
        return Ok(result);
    }
    let (words, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(Error::Corrupt);
    }
    let capacity = (bytes.len() / 2).checked_mul(3).ok_or(Error::Limit)?;
    result
        .try_reserve_exact(capacity)
        .map_err(|_| Error::OutOfMemory)?;
    let words = words.iter().copied().map(|word| {
        if encoding == TextEncoding::Utf16Le {
            u16::from_le_bytes(word)
        } else {
            u16::from_be_bytes(word)
        }
    });
    for character in char::decode_utf16(words) {
        result.push(character.map_err(|_| Error::InvalidValue)?);
    }
    Ok(result)
}

#[derive(Clone, Copy)]
pub struct Record<'a> {
    len: usize,
    serial: &'a [u8],
    data: &'a [u8],
    encoding: TextEncoding,
}

impl<'a> Record<'a> {
    pub(crate) fn read(bytes: &'a [u8], encoding: TextEncoding) -> Result<Self> {
        let (header, start) = take_varint(bytes)?;
        let header = usize::try_from(header).map_err(|_| Error::Corrupt)?;
        let serial = bytes.get(start..header).ok_or(Error::Corrupt)?;
        Ok(Self {
            len: bytes.len(),
            serial,
            data: &bytes[header..],
            encoding,
        })
    }

    pub(crate) fn encoded_len(self) -> usize {
        self.len
    }
    /// Values are decoded without copying. The iterator checks the complete record when exhausted.
    pub fn values(self) -> RecordValues<'a> {
        RecordValues {
            record: self,
            finished: false,
        }
    }
}

pub struct RecordValues<'a> {
    record: Record<'a>,
    finished: bool,
}

fn serial_len(serial: u64) -> Result<usize> {
    match serial {
        0 | 8 | 9 => Ok(0),
        1..=4 => Ok(serial as usize),
        5 => Ok(6),
        6 | 7 => Ok(8),
        10 | 11 => Err(Error::Corrupt),
        _ => usize::try_from((serial - 12) / 2).map_err(|_| Error::Corrupt),
    }
}

impl<'a> Iterator for RecordValues<'a> {
    type Item = Result<SqliteValue<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        if self.record.serial.is_empty() {
            self.finished = true;
            return (!self.record.data.is_empty()).then_some(Err(Error::Corrupt));
        }
        let result = (|| {
            let (serial, offset) = take_varint(self.record.serial)?;
            let length = serial_len(serial)?;
            let (bytes, rest) = self
                .record
                .data
                .split_at_checked(length)
                .ok_or(Error::Corrupt)?;
            self.record.serial = &self.record.serial[offset..];
            self.record.data = rest;
            Ok(match serial {
                0 => SqliteValue::Null,
                1..=6 => {
                    let mut word = [if bytes[0] >= 128 { 0xff } else { 0 }; 8];
                    word[8 - length..].copy_from_slice(bytes);
                    SqliteValue::Integer(i64::from_be_bytes(word))
                }
                7 => {
                    let value = f64::from_be_bytes(bytes.try_into().map_err(|_| Error::Corrupt)?);
                    if value.is_nan() {
                        SqliteValue::Null
                    } else {
                        SqliteValue::Real(value)
                    }
                }
                8 => SqliteValue::Integer(0),
                9 => SqliteValue::Integer(1),
                number if number % 2 == 0 => SqliteValue::Blob(bytes),
                _ => SqliteValue::Text(bytes, self.record.encoding),
            })
        })();
        self.finished = result.is_err();
        Some(result)
    }
}
