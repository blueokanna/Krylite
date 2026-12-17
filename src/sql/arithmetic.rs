use super::{Error, Result, Token, Value};
use crate::sqlite::TextEncoding;
use alloc::vec::Vec;

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum Operator {
    Add = b'+',
    Subtract = b'-',
    Multiply = b'*',
    Divide = b'/',
}

impl Operator {
    pub(super) fn parse(token: &Token<'_>) -> Option<(Self, u8)> {
        Some(match token {
            Token::Mark(b'+') => (Self::Add, 1),
            Token::Mark(b'-') => (Self::Subtract, 1),
            Token::Mark(b'*') => (Self::Multiply, 2),
            Token::Mark(b'/') => (Self::Divide, 2),
            _ => return None,
        })
    }

    pub(super) fn evaluate(
        self,
        left: &Value,
        right: &Value,
        encoding: TextEncoding,
    ) -> Result<Value> {
        use Number::{Integer, Real};
        if matches!(left, Value::Null) || matches!(right, Value::Null) {
            return Ok(Value::Null);
        }
        let (left, right) = (
            Number::read(left, encoding)?,
            Number::read(right, encoding)?,
        );
        if matches!(self, Self::Divide) && matches!(right, Integer(0) | Real(0.0)) {
            return Ok(Value::Null);
        }
        if let (Integer(a), Integer(b)) = (left, right) {
            let integer = match self {
                Self::Add => a.checked_add(b),
                Self::Subtract => a.checked_sub(b),
                Self::Multiply => a.checked_mul(b),
                Self::Divide => a.checked_div(b),
            };
            if let Some(integer) = integer {
                return Ok(Value::Integer(integer));
            }
        }
        let (a, b) = (left.real(), right.real());
        let real = match self {
            Self::Add => a + b,
            Self::Subtract => a - b,
            Self::Multiply => a * b,
            Self::Divide => a / b,
        };
        Ok(if real.is_nan() {
            Value::Null
        } else {
            Value::Real(real)
        })
    }
}

#[derive(Clone, Copy)]
enum Number {
    Integer(i64),
    Real(f64),
}

impl Number {
    fn read(value: &Value, encoding: TextEncoding) -> Result<Self> {
        Ok(match value {
            Value::Null => unreachable!(),
            Value::Integer(n) => Self::Integer(*n),
            Value::Real(n) => Self::Real(*n),
            Value::Text(text) => Self::prefix(text.as_bytes()),
            Value::Blob(bytes) if encoding == TextEncoding::Utf8 => Self::prefix(bytes),
            Value::Blob(bytes) => {
                let low = usize::from(encoding == TextEncoding::Utf16Be);
                let mut ascii = Vec::new();
                for pair in bytes.as_chunks::<2>().0 {
                    if pair[1 - low] != 0 || !pair[low].is_ascii() {
                        break;
                    }
                    ascii.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                    ascii.push(pair[low]);
                }
                Self::prefix(&ascii)
            }
        })
    }

    fn real(self) -> f64 {
        match self {
            Self::Integer(n) => n as f64,
            Self::Real(n) => n,
        }
    }

    fn prefix(bytes: &[u8]) -> Self {
        fn space(byte: u8) -> bool {
            matches!(byte, b' ' | b'\t'..=b'\r')
        }

        fn digits(bytes: &[u8]) -> usize {
            bytes.iter().take_while(|b| b.is_ascii_digit()).count()
        }

        // Arithmetic accepts a numeric prefix of text or a blob, including
        // real syntax for whole numbers. Affinity conversion needs the whole string.
        let bytes = &bytes[bytes.iter().take_while(|&&b| space(b)).count()..];
        let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
        let whole = digits(&bytes[sign..]);
        let mut end = sign + whole;
        let mut fraction = 0;
        if bytes.get(end) == Some(&b'.') {
            fraction = digits(&bytes[end + 1..]);
            end += 1 + fraction;
        }
        if whole == 0 && fraction == 0 {
            return Self::Integer(0);
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let start = end + 1 + usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let count = digits(&bytes[start..]);
            if count != 0 {
                end = start + count;
            }
        }
        let text = core::str::from_utf8(&bytes[..end]).expect("ASCII numeric prefix");
        // A NUL terminates SQLite's real conversion but prevents an integer parse.
        let nul = bytes[end..].iter().copied().find(|&b| !space(b)) == Some(0);
        if !nul && let Ok(n) = text.parse() {
            return Self::Integer(n);
        }
        Self::Real(text.parse().expect("valid numeric prefix"))
    }
}
