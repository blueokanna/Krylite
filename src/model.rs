use alloc::{borrow::Cow, collections::BTreeMap, format, string::String, vec::Vec};
use core::ops::{ControlFlow, RangeInclusive};

use crate::blake3;
use crate::tree::{self, Hash, Tree};
use crate::{Error, Result, Shared, Weak};

pub(crate) const MAX_NAME: usize = 255;
pub(crate) const MAX_COLUMNS: usize = 256;
pub(crate) const MAX_VALUE: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Affinity {
    Blob,
    Text,
    Integer,
    Real,
    Numeric,
}

impl Affinity {
    pub(crate) fn apply(self, value: Value) -> Value {
        match (self, value) {
            (Self::Text, Value::Integer(value)) => Value::Text(format!("{value}")),
            (Self::Text, Value::Real(value)) => Value::Text(real_text(value)),
            (Self::Integer | Self::Numeric | Self::Real, Value::Text(text)) => {
                numeric(&text).map_or(Value::Text(text), |value| self.apply(value))
            }
            (Self::Real, Value::Integer(value)) => Value::Real(value as f64),
            (Self::Integer | Self::Numeric, Value::Real(value)) => {
                integer(value).map_or(Value::Real(value), Value::Integer)
            }
            (_, value) => value,
        }
    }
}

fn real_text(value: f64) -> String {
    fn trim_fraction(text: &mut String) {
        if let Some(decimal) = text.find('.') {
            let kept = text.trim_end_matches('0').len().max(decimal + 2);
            text.truncate(kept);
        } else {
            text.push_str(".0");
        }
    }

    if value == 0.0 {
        return String::from("0.0");
    }
    if value.is_infinite() {
        return String::from(if value.is_sign_negative() {
            "-Inf"
        } else {
            "Inf"
        });
    }
    let scientific = format!("{value:.14e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent = exponent.parse::<i32>().expect("formatted float exponent");
    if (-4..15).contains(&exponent) {
        let precision = (14 - exponent) as usize;
        let mut fixed = format!("{value:.precision$}");
        trim_fraction(&mut fixed);
        fixed
    } else {
        let mut mantissa = String::from(mantissa);
        trim_fraction(&mut mantissa);
        format!("{mantissa}e{exponent:+03}")
    }
}

pub(crate) fn numeric(text: &str) -> Option<Value> {
    let text = text.trim_ascii();
    if let Ok(value) = text.parse::<i64>() {
        return Some(Value::Integer(value));
    }
    let value = text.parse::<f64>().ok()?;
    (value.is_finite() || (value.is_infinite() && text.bytes().any(|byte| byte.is_ascii_digit())))
        .then_some(Value::Real(value))
}

fn integer(real: f64) -> Option<i64> {
    if real >= i64::MAX as f64 || real <= i64::MIN as f64 {
        return None;
    }
    let candidate = real as i64;
    (candidate as f64 == real).then_some(candidate)
}

pub(crate) fn integer_key(value: &Value) -> Option<i64> {
    match value {
        Value::Integer(key) => Some(*key),
        Value::Real(real) => integer(*real),
        Value::Text(text) => integer_key(&numeric(text)?),
        _ => None,
    }
}

pub(crate) type Row = Shared<[Value]>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Column {
    pub name: String,
    pub affinity: Affinity,
}

impl Column {
    pub fn new(name: impl Into<String>, affinity: Affinity) -> Self {
        Self {
            name: name.into(),
            affinity,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Schema {
    columns: Vec<Column>,
    primary_key: usize,
    pub(crate) without_rowid: bool,
    pub(crate) hash: Hash,
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME && !name.contains('\0')
}

pub(crate) fn table_name(name: &str) -> Result<Cow<'_, str>> {
    if !valid_name(name)
        || name
            .as_bytes()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"sqlite_"))
    {
        return Err(Error::InvalidSchema);
    }
    Ok(fold_name(name))
}

fn fold_name(name: &str) -> Cow<'_, str> {
    if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(name.to_ascii_lowercase())
    } else {
        Cow::Borrowed(name)
    }
}

pub(crate) fn hash_bytes(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

pub(crate) fn hash_value(hash: &mut blake3::Hasher, value: &Value) {
    match value {
        Value::Null => {
            hash.update(&[0]);
        }
        Value::Integer(value) => {
            hash.update(&[1]);
            hash.update(&value.to_le_bytes());
        }
        Value::Real(value) => {
            hash.update(&[2]);
            hash.update(&value.to_bits().to_le_bytes());
        }
        Value::Text(value) => {
            hash.update(&[3]);
            hash_bytes(hash, value.as_bytes());
        }
        Value::Blob(value) => {
            hash.update(&[4]);
            hash_bytes(hash, value);
        }
    }
}

impl Schema {
    pub fn new(columns: Vec<Column>, primary_key: usize) -> Result<Self> {
        if columns.is_empty()
            || columns.len() > MAX_COLUMNS
            || columns
                .get(primary_key)
                .is_none_or(|column| column.affinity != Affinity::Integer)
        {
            return Err(Error::InvalidSchema);
        }
        let mut hasher = blake3::Hasher::new();
        // This version 1 tag contributes to the persisted catalog root.
        hasher.update(b"sqrust/schema/1");
        hasher.update(&(primary_key as u64).to_le_bytes());
        hasher.update(&(columns.len() as u64).to_le_bytes());
        for (index, column) in columns.iter().enumerate() {
            if !valid_name(&column.name)
                || columns[..index]
                    .iter()
                    .any(|previous| previous.name.eq_ignore_ascii_case(&column.name))
            {
                return Err(Error::InvalidSchema);
            }
            hash_bytes(&mut hasher, column.name.as_bytes());
            hasher.update(&[column.affinity as u8]);
        }
        Ok(Self {
            columns,
            primary_key,
            without_rowid: false,
            hash: *hasher.finalize().as_bytes(),
        })
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub fn primary_key(&self) -> usize {
        self.primary_key
    }

    pub(crate) fn column(&self, name: &str) -> Result<usize> {
        self.columns
            .iter()
            .take(self.columns.len() - usize::from(self.without_rowid))
            .position(|column| column.name.eq_ignore_ascii_case(name))
            .ok_or(Error::NoSuchColumn)
    }

    pub(crate) fn make_row(&self, mut values: Vec<Value>, key: i64) -> Result<Row> {
        self.coerce_row(&mut values, key)?;
        Ok(Shared::from(values))
    }

    pub(crate) fn coerce_row(&self, values: &mut [Value], key: i64) -> Result<()> {
        if values.len() != self.columns.len() {
            return Err(Error::InvalidValue);
        }
        values[self.primary_key] = Value::Integer(key);
        for (value, column) in values.iter_mut().zip(&self.columns) {
            check_value(value)?;
            let converted = column
                .affinity
                .apply(core::mem::replace(value, Value::Null));
            check_value(&converted)?;
            *value = converted;
        }
        Ok(())
    }
}

pub(crate) fn check_value(value: &Value) -> Result<()> {
    match value {
        Value::Text(text) if text.len() > MAX_VALUE => Err(Error::Limit),
        Value::Blob(blob) if blob.len() > MAX_VALUE => Err(Error::Limit),
        Value::Real(real) if real.is_nan() => Err(Error::InvalidValue),
        _ => Ok(()),
    }
}

#[derive(Clone)]
pub(crate) struct Table {
    pub(crate) schema: Shared<Schema>,
    pub(crate) tree: Tree,
}

#[derive(Clone, Default)]
pub(crate) struct State {
    pub(crate) tables: BTreeMap<String, Shared<Table>>,
    pub(crate) sequence: u64,
}

impl State {
    pub(crate) fn root(&self) -> Hash {
        let mut hasher = blake3::Hasher::new();
        // This version 1 tag contributes to the persisted catalog root.
        hasher.update(b"sqrust/catalog/1");
        hasher.update(&(self.tables.len() as u64).to_le_bytes());
        for (name, table) in &self.tables {
            hash_bytes(&mut hasher, name.as_bytes());
            hasher.update(&table.schema.hash);
            match &table.tree {
                Some(tree) => {
                    hasher.update(&[1]);
                    hasher.update(&tree.hash);
                }
                None => {
                    hasher.update(&[0]);
                }
            }
        }
        *hasher.finalize().as_bytes()
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Bounds {
    pub(crate) start: i64,
    pub(crate) end: i64,
}

impl Bounds {
    pub(crate) const ALL: Self = Self {
        start: i64::MIN,
        end: i64::MAX,
    };
}

impl From<RangeInclusive<i64>> for Bounds {
    fn from(range: RangeInclusive<i64>) -> Self {
        if range.is_empty() {
            return Self { start: 1, end: 0 };
        }
        Self {
            start: *range.start(),
            end: *range.end(),
        }
    }
}

/// A consistent, immutable view. Dropping the last view releases its unshared nodes.
#[derive(Clone)]
pub struct Snapshot {
    data: Shared<SnapshotData>,
}

struct SnapshotData {
    state: State,
    origin: Shared<()>,
    root: Hash,
}

/// A reference to a specific snapshot version that does not retain its tree.
#[derive(Clone)]
pub struct WeakSnapshot {
    data: Weak<SnapshotData>,
}

impl WeakSnapshot {
    /// Obtain the original version if the database or another view still holds it.
    pub fn upgrade(&self) -> Option<Snapshot> {
        self.data.upgrade().map(|data| Snapshot { data })
    }
}

impl Snapshot {
    /// Cache this snapshot's identity without extending the lifetime of its rows.
    pub fn downgrade(&self) -> WeakSnapshot {
        WeakSnapshot {
            data: Shared::downgrade(&self.data),
        }
    }

    pub(crate) fn new(state: State, origin: Shared<()>) -> Self {
        Self {
            data: Shared::new(SnapshotData {
                root: state.root(),
                state,
                origin,
            }),
        }
    }

    pub(crate) fn state(&self) -> &State {
        &self.data.state
    }

    pub(crate) fn same_database(&self, other: &Self) -> bool {
        Shared::ptr_eq(&self.data.origin, &other.data.origin)
    }

    pub(crate) fn advance(&self, state: State) -> Self {
        Self::new(state, self.data.origin.clone())
    }

    pub fn sequence(&self) -> u64 {
        self.state().sequence
    }

    pub fn integrity_root(&self) -> [u8; 32] {
        self.data.root
    }

    pub fn begin(&self) -> crate::Transaction {
        crate::Transaction::new(self.clone())
    }

    fn table(&self, name: &str) -> Result<&Table> {
        let name = fold_name(name);
        self.state()
            .tables
            .get(name.as_ref())
            .map(Shared::as_ref)
            .ok_or(Error::NoSuchTable)
    }

    pub fn schema(&self, table: &str) -> Result<&Schema> {
        Ok(&self.table(table)?.schema)
    }

    pub fn get(&self, table: &str, key: i64) -> Result<Option<&[Value]>> {
        Ok(tree::get(&self.table(table)?.tree, key).map(Shared::as_ref))
    }

    pub fn count(&self, table: &str) -> Result<u64> {
        Ok(self
            .table(table)?
            .tree
            .as_ref()
            .map_or(0, |node| node.count))
    }

    /// Count an inclusive primary-key interval using cached subtree sizes.
    pub fn count_range(&self, table: &str, keys: RangeInclusive<i64>) -> Result<u64> {
        Ok(tree::count(&self.table(table)?.tree, keys.into()))
    }

    pub fn scan<B>(
        &self,
        table: &str,
        keys: RangeInclusive<i64>,
        descending: bool,
        mut visit: impl FnMut(i64, &[Value]) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        Ok(tree::scan(
            &self.table(table)?.tree,
            keys.into(),
            descending,
            &mut visit,
        ))
    }
}
