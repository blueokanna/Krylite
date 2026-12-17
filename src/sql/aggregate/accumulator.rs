use super::*;
use alloc::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Count,
    Sum,
    Total,
    Avg,
    Min,
    Max,
}

impl Kind {
    pub(super) fn sums_values(self) -> bool {
        matches!(self, Self::Sum | Self::Total | Self::Avg)
    }
}

#[derive(Clone, Copy, Default)]
struct Compensated {
    real: f64,
    correction: f64,
}

impl Compensated {
    // Neumaier compensation preserves small terms across cancellation.
    fn add_real(&mut self, value: f64) {
        let next = self.real + value;
        if next.is_finite() {
            self.correction += if self.real.abs() >= value.abs() {
                (self.real - next) + value
            } else {
                (value - next) + self.real
            };
        }
        self.real = next;
    }

    fn add_integer(&mut self, value: i64) {
        // Split large integers into two exactly representable doubles.
        let low = value % 16384;
        if value.unsigned_abs() >= 1 << 52 {
            self.add_real((value - low) as f64);
            self.add_real(low as f64);
        } else {
            self.add_real(value as f64);
        }
    }

    fn value(self) -> f64 {
        self.real + self.correction
    }
}

#[derive(Default)]
struct Sum {
    integer: i64,
    float: Compensated,
    approximate: bool,
    overflow: bool,
}

impl Sum {
    fn add(&mut self, value: &Value) {
        let number = sum_number(value);
        if !self.approximate {
            if let Number::Integer(n) = number {
                if let Some(next) = self.integer.checked_add(n) {
                    self.integer = next;
                    return;
                }
                self.overflow = true;
            }
            self.approximate = true;
            self.float.add_integer(self.integer);
        }
        match number {
            Number::Integer(n) => self.float.add_integer(n),
            Number::Real(n) => {
                // A later REAL input makes an earlier integer overflow non-fatal.
                self.overflow = false;
                self.float.add_real(n);
            }
        }
    }

    fn value(&self, kind: Kind, count: i64) -> Result<Value> {
        if count == 0 && kind != Kind::Total {
            return Ok(Value::Null);
        }
        if kind == Kind::Sum {
            if self.overflow {
                return Err(Error::InvalidValue);
            }
            if !self.approximate {
                return Ok(Value::Integer(self.integer));
            }
        }
        let mut total = if self.approximate {
            self.float.value()
        } else {
            self.integer as f64
        };
        if kind == Kind::Avg {
            total /= count as f64;
        }
        Ok(if total.is_nan() {
            Value::Null
        } else {
            Value::Real(total)
        })
    }
}

#[derive(Default)]
pub(super) struct WindowSum {
    integer: i128,
    finite: Compensated,
    count: usize,
    real_count: usize,
    infinities: [usize; 2],
}

impl WindowSum {
    pub(super) fn add(&mut self, value: &Value) {
        if is_null(value) {
            return;
        }
        self.count += 1;
        match sum_number(value) {
            Number::Integer(n) => self.integer += i128::from(n),
            Number::Real(n) => {
                self.real_count += 1;
                if n.is_infinite() {
                    self.infinities[usize::from(n.is_sign_negative())] += 1;
                } else {
                    self.finite.add_real(n);
                }
            }
        }
    }

    pub(super) fn remove(&mut self, value: &Value) {
        if is_null(value) {
            return;
        }
        self.count -= 1;
        match sum_number(value) {
            Number::Integer(n) => self.integer -= i128::from(n),
            Number::Real(n) => {
                self.real_count -= 1;
                if n.is_infinite() {
                    self.infinities[usize::from(n.is_sign_negative())] -= 1;
                } else if self.real_count == self.infinities[0] + self.infinities[1] {
                    self.finite = Compensated::default();
                } else {
                    self.finite.add_real(-n);
                }
            }
        }
    }

    pub(super) fn needs_rebuild(&self) -> bool {
        !self.finite.value().is_finite()
    }

    pub(super) fn value(&self, kind: Kind) -> Result<Value> {
        if self.count == 0 && kind != Kind::Total {
            return Ok(Value::Null);
        }
        if kind == Kind::Sum && self.real_count == 0 {
            let exact = i64::try_from(self.integer).map_err(|_| Error::InvalidValue)?;
            return Ok(Value::Integer(exact));
        }
        let mut value = match self.infinities {
            [0, 0] if self.real_count == 0 => self.integer as f64,
            [0, 0] => {
                let mut sum = self.finite;
                // Add integer chunks without first rounding the exact sum to f64.
                let radix = 1_i128 << 52;
                let mut integer = self.integer;
                let mut scale = 1.0;
                while integer != 0 {
                    sum.add_real((integer % radix) as f64 * scale);
                    integer /= radix;
                    scale *= radix as f64;
                }
                sum.value()
            }
            [_, 0] => f64::INFINITY,
            [0, _] => f64::NEG_INFINITY,
            [_, _] => return Ok(Value::Null),
        };
        if kind == Kind::Avg {
            value /= self.count as f64;
        }
        Ok(if value.is_nan() {
            Value::Null
        } else {
            Value::Real(value)
        })
    }
}

enum Number {
    Integer(i64),
    Real(f64),
}

fn sum_number(value: &Value) -> Number {
    match value {
        Value::Integer(n) => Number::Integer(*n),
        Value::Real(n) => Number::Real(*n),
        Value::Text(text) => match numeric(text) {
            Some(Value::Integer(n)) => Number::Integer(n),
            Some(Value::Real(n)) => Number::Real(n),
            _ => Number::Real(prefix(text.as_bytes())),
        },
        Value::Blob(bytes) => Number::Real(prefix(bytes)),
        Value::Null => unreachable!(),
    }
}

fn is_null(value: &Value) -> bool {
    matches!(value, Value::Null) || matches!(value, Value::Real(r) if r.is_nan())
}

// Non-numeric text and blobs contribute their leading decimal number, or 0.0.
fn prefix(bytes: &[u8]) -> f64 {
    let bytes = bytes.trim_ascii_start();
    let mut end = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let mut cursor = end + 1;
        if matches!(bytes.get(cursor), Some(b'+' | b'-')) {
            cursor += 1;
        }
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
            end = cursor;
        }
    }
    core::str::from_utf8(&bytes[..end])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0)
}

pub(super) struct Accumulator {
    kind: Kind,
    count: i64,
    sum: Sum,
    extreme: Value,
    seen: Option<BTreeSet<Key>>,
}

impl Accumulator {
    pub(super) fn new(kind: Kind, distinct: bool) -> Self {
        Self {
            kind,
            count: 0,
            sum: Sum::default(),
            extreme: Value::Null,
            seen: distinct.then(BTreeSet::new),
        }
    }

    pub(super) fn step(&mut self, value: &Value) -> Result<()> {
        if is_null(value) {
            return Ok(());
        }
        if let Some(seen) = &mut self.seen
            && !seen.insert(Key(vec![value.clone()]))
        {
            return Ok(());
        }
        self.count = self.count.checked_add(1).ok_or(Error::Limit)?;
        match self.kind {
            Kind::Count => (),
            Kind::Sum | Kind::Total | Kind::Avg => self.sum.add(value),
            Kind::Min | Kind::Max => {
                let better = if self.kind == Kind::Min {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                if self.count == 1 || compare(value, &self.extreme) == better {
                    self.extreme = value.clone();
                }
            }
        }
        Ok(())
    }

    pub(super) fn remove_count(&mut self, value: &Value) {
        debug_assert!(self.kind == Kind::Count && self.seen.is_none());
        self.count -= i64::from(!is_null(value));
    }

    pub(super) fn value(&self) -> Result<Value> {
        match self.kind {
            Kind::Count => Ok(Value::Integer(self.count)),
            Kind::Min | Kind::Max => Ok(self.extreme.clone()),
            kind => self.sum.value(kind, self.count),
        }
    }
}
