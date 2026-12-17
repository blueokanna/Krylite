package krylite

/*
#cgo CFLAGS: -I${SRCDIR}/../include
#cgo !windows LDFLAGS: -lkrylite_bridge
#include <stdlib.h>
#include "krylite.h"
*/
import "C"

import (
	"errors"
	"fmt"
	"math"
	"unsafe"
)

// Native status codes.
const (
	CodeOK               Code = C.KRYLITE_OK
	CodeInvalidArgument  Code = C.KRYLITE_INVALID_ARGUMENT
	CodeInvalidHandle    Code = C.KRYLITE_INVALID_HANDLE
	CodeTransactionState Code = C.KRYLITE_TRANSACTION_STATE
	CodeStorage          Code = C.KRYLITE_STORAGE
	CodeIndeterminate    Code = C.KRYLITE_INDETERMINATE
	CodePoisoned         Code = C.KRYLITE_POISONED
	CodeCorrupt          Code = C.KRYLITE_CORRUPT
	CodeConflict         Code = C.KRYLITE_CONFLICT
	CodeBusy             Code = C.KRYLITE_BUSY
	CodeBufferTooSmall   Code = C.KRYLITE_BUFFER_TOO_SMALL
	CodeOutOfMemory      Code = C.KRYLITE_OUT_OF_MEMORY
	CodeLimit            Code = C.KRYLITE_LIMIT
	CodeInvalidConfig    Code = C.KRYLITE_INVALID_CONFIG
	CodeInvalidSchema    Code = C.KRYLITE_INVALID_SCHEMA
	CodeInvalidValue     Code = C.KRYLITE_INVALID_VALUE
	CodeAlreadyExists    Code = C.KRYLITE_ALREADY_EXISTS
	CodeNoSuchTable      Code = C.KRYLITE_NO_SUCH_TABLE
	CodeNoSuchColumn     Code = C.KRYLITE_NO_SUCH_COLUMN
	CodeConstraint       Code = C.KRYLITE_CONSTRAINT
	CodeBindings         Code = C.KRYLITE_BINDINGS
	CodeUnsupported      Code = C.KRYLITE_UNSUPPORTED
	CodeSyntax           Code = C.KRYLITE_SYNTAX
	CodeInternal         Code = C.KRYLITE_INTERNAL
)

// SQL value kinds.
const (
	KindNull    ValueKind = C.KRYLITE_VALUE_NULL
	KindInteger ValueKind = C.KRYLITE_VALUE_INTEGER
	KindReal    ValueKind = C.KRYLITE_VALUE_REAL
	KindText    ValueKind = C.KRYLITE_VALUE_TEXT
	KindBlob    ValueKind = C.KRYLITE_VALUE_BLOB
)

// Statement result kinds.
const (
	ResultChanges ResultKind = C.KRYLITE_RESULT_CHANGES
	ResultRows    ResultKind = C.KRYLITE_RESULT_ROWS
)

type nativeHandle C.uint64_t

func statusError(op string, status C.uint64_t) error {
	code := Code(status)
	if code == CodeOK {
		return nil
	}
	return &Error{Op: op, Code: code, Detail: uint32(status >> 32)}
}

func openNative(path string, memory bool) (nativeHandle, error) {
	if version := C.krylite_abi_version(); version != C.KRYLITE_ABI_VERSION {
		return 0, fmt.Errorf("krylite: native ABI version %d, expected %d", version, C.KRYLITE_ABI_VERSION)
	}
	var handle C.uint64_t
	if memory {
		status := C.krylite_open_memory(&handle)
		return nativeHandle(handle), statusError("open memory", status)
	}
	status := C.krylite_open((*C.uint8_t)(unsafe.StringData(path)), C.size_t(len(path)), &handle)
	return nativeHandle(handle), statusError("open", status)
}

func (h nativeHandle) close() error {
	return statusError("close", C.krylite_close(C.uint64_t(h)))
}

func (h nativeHandle) begin() error {
	return statusError("begin", C.krylite_begin(C.uint64_t(h)))
}

func (h nativeHandle) commit() (uint64, error) {
	var sequence C.uint64_t
	status := C.krylite_commit(C.uint64_t(h), &sequence)
	return uint64(sequence), statusError("commit", status)
}

func (h nativeHandle) rollback() error {
	return statusError("rollback", C.krylite_rollback(C.uint64_t(h)))
}

func (h nativeHandle) checkpoint() error {
	return statusError("checkpoint", C.krylite_checkpoint(C.uint64_t(h)))
}

func (h nativeHandle) execute(sql string, params []Value) (result Result, err error) {
	var stmt C.uint64_t
	status := C.krylite_prepare((*C.uint8_t)(unsafe.StringData(sql)), C.size_t(len(sql)), &stmt)
	if err := statusError("prepare", status); err != nil {
		return Result{}, err
	}
	defer func() {
		mergeReleaseError(&err, "release statement", C.krylite_statement_release(stmt))
	}()

	var count C.size_t
	if err := statusError("parameter count", C.krylite_parameter_count(stmt, &count)); err != nil {
		return Result{}, err
	}
	if count != C.size_t(len(params)) {
		return Result{}, &Error{Op: "execute", Code: CodeBindings}
	}

	values, payload, err := packParameters(params)
	if err != nil {
		return Result{}, err
	}
	defer C.free(unsafe.Pointer(values))
	defer C.free(payload)

	var handle C.uint64_t
	if err := statusError("execute", C.krylite_execute(C.uint64_t(h), stmt, values, count, &handle)); err != nil {
		return Result{}, err
	}
	defer func() {
		mergeReleaseError(&err, "release result", C.krylite_result_release(handle))
	}()
	return copyResult(handle)
}

func mergeReleaseError(err *error, op string, status C.uint64_t) {
	if releaseErr := statusError(op, status); releaseErr != nil {
		if *err == nil {
			*err = releaseErr
		} else {
			*err = errors.Join(*err, releaseErr)
		}
	}
}

// packParameters puts the array and its byte spans in C memory. The caller
// frees both allocations after execute, which only borrows them for the call.
func packParameters(params []Value) (*C.krylite_value, unsafe.Pointer, error) {
	if len(params) == 0 {
		return nil, nil, nil
	}
	if len(params) > math.MaxInt/C.sizeof_krylite_value {
		return nil, nil, &Error{Op: "pack parameters", Code: CodeLimit}
	}
	size := 0
	for _, value := range params {
		length := len(value.text) + len(value.blob)
		if length > math.MaxInt-size {
			return nil, nil, &Error{Op: "pack parameters", Code: CodeLimit}
		}
		size += length
	}

	values := (*C.krylite_value)(C.calloc(C.size_t(len(params)), C.sizeof_krylite_value))
	if values == nil {
		return nil, nil, &Error{Op: "pack parameters", Code: CodeOutOfMemory}
	}
	var payload unsafe.Pointer
	if size != 0 {
		payload = C.calloc(1, C.size_t(size))
		if payload == nil {
			C.free(unsafe.Pointer(values))
			return nil, nil, &Error{Op: "pack parameters", Code: CodeOutOfMemory}
		}
	}

	packed := unsafe.Slice(values, len(params))
	data := unsafe.Slice((*byte)(payload), size)
	for i, value := range params {
		item := &packed[i]
		item.kind = C.uint32_t(value.kind)
		item.integer = C.int64_t(value.integer)
		item.real = C.double(value.real)
		var length int
		switch value.kind {
		case KindText:
			length = copy(data, value.text)
		case KindBlob:
			length = copy(data, value.blob)
		}
		if length != 0 {
			item.data = (*C.uint8_t)(unsafe.SliceData(data))
			item.len = C.size_t(length)
			data = data[length:]
		}
	}
	return values, payload, nil
}

func copyResult(handle C.uint64_t) (Result, error) {
	var info C.krylite_result_info
	if err := statusError("result info", C.krylite_result_get_info(handle, &info)); err != nil {
		return Result{}, err
	}
	kind := ResultKind(info.kind)
	if kind == ResultChanges {
		return Result{Kind: kind, Changes: uint64(info.changes)}, nil
	}
	if kind != ResultRows {
		return Result{}, &Error{Op: "result info", Code: CodeInternal}
	}
	if info.rows > C.size_t(math.MaxInt) || info.columns > C.size_t(math.MaxInt) {
		return Result{}, &Error{Op: "result info", Code: CodeLimit}
	}

	columns := make([]string, int(info.columns))
	for i := range columns {
		var name C.krylite_bytes
		if err := statusError("result column", C.krylite_result_column(handle, C.size_t(i), &name)); err != nil {
			return Result{}, err
		}
		data, err := borrowedBytes("result column", name.data, name.len)
		if err != nil {
			return Result{}, err
		}
		columns[i] = string(data)
	}
	rows := make([][]Value, int(info.rows))
	var cells []C.krylite_value
	if len(rows) != 0 {
		cells = make([]C.krylite_value, len(columns))
	}
	// The Go buffer starts zeroed and the ABI writes only scalar fields and
	// borrowed native pointers. Keep the result alive until each span is copied.
	for i := range rows {
		status := C.krylite_result_row(handle, C.size_t(i), unsafe.SliceData(cells), info.columns)
		if err := statusError("result row", status); err != nil {
			return Result{}, err
		}
		row := make([]Value, len(cells))
		for j, cell := range cells {
			value, err := copyValue(cell)
			if err != nil {
				return Result{}, err
			}
			row[j] = value
		}
		rows[i] = row
	}
	return Result{Kind: kind, Columns: columns, Rows: rows}, nil
}

func copyValue(cell C.krylite_value) (Value, error) {
	switch kind := ValueKind(cell.kind); kind {
	case KindNull:
		return Null(), nil
	case KindInteger:
		return Integer(int64(cell.integer)), nil
	case KindReal:
		return Real(float64(cell.real)), nil
	case KindText, KindBlob:
		data, err := borrowedBytes("result value", cell.data, cell.len)
		if err != nil {
			return Value{}, err
		}
		if kind == KindText {
			return Text(string(data)), nil
		}
		return Blob(data), nil
	default:
		return Value{}, &Error{Op: "result value", Code: CodeInternal}
	}
}

func borrowedBytes(op string, ptr *C.uint8_t, size C.size_t) ([]byte, error) {
	if size > C.size_t(math.MaxInt) {
		return nil, &Error{Op: op, Code: CodeLimit}
	}
	if ptr == nil && size != 0 {
		return nil, &Error{Op: op, Code: CodeInternal}
	}
	return unsafe.Slice((*byte)(unsafe.Pointer(ptr)), int(size)), nil
}
