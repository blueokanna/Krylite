package krylite

// ValueKind identifies the SQL type of a Value.
type ValueKind uint32

// Value is an immutable SQL value. Its zero value is SQL NULL.
type Value struct {
	kind    ValueKind
	integer int64
	real    float64
	text    string
	blob    []byte
}

// Null returns SQL NULL.
func Null() Value { return Value{} }

// Integer returns a signed 64-bit SQL integer.
func Integer(n int64) Value { return Value{kind: KindInteger, integer: n} }

// Real returns a 64-bit SQL real value.
func Real(n float64) Value { return Value{kind: KindReal, real: n} }

// Text returns a SQL text value. The engine requires valid UTF-8.
func Text(s string) Value { return Value{kind: KindText, text: s} }

// Blob copies b into a SQL blob. A nil slice produces an empty blob.
func Blob(b []byte) Value { return Value{kind: KindBlob, blob: append([]byte{}, b...)} }

// Kind returns the SQL type.
func (v Value) Kind() ValueKind { return v.kind }

// Integer returns the value and whether it is an integer.
func (v Value) Integer() (int64, bool) { return v.integer, v.kind == KindInteger }

// Real returns the value and whether it is real.
func (v Value) Real() (float64, bool) { return v.real, v.kind == KindReal }

// Text returns the value and whether it is text.
func (v Value) Text() (string, bool) { return v.text, v.kind == KindText }

// Blob returns a copy of the bytes and whether the value is a blob. An empty
// blob returns a non-nil, zero-length slice.
func (v Value) Blob() ([]byte, bool) {
	if v.kind != KindBlob {
		return nil, false
	}
	return append([]byte{}, v.blob...), true
}

// ResultKind identifies whether a statement returned rows or a change count.
type ResultKind uint32

// Result contains a statement's complete result in Go-owned memory. Changes
// is set for ResultChanges. Columns and Rows are set for ResultRows.
type Result struct {
	Kind    ResultKind
	Changes uint64
	Columns []string
	Rows    [][]Value
}
