package krylite

import "fmt"

// Code is a Krylite ABI status code.
type Code uint32

var codeNames = [...]string{
	CodeOK:               "ok",
	CodeInvalidArgument:  "invalid argument",
	CodeInvalidHandle:    "invalid handle",
	CodeTransactionState: "transaction state",
	CodeStorage:          "storage",
	CodeIndeterminate:    "indeterminate",
	CodePoisoned:         "poisoned",
	CodeCorrupt:          "corrupt",
	CodeConflict:         "conflict",
	CodeBusy:             "busy",
	CodeBufferTooSmall:   "buffer too small",
	CodeOutOfMemory:      "out of memory",
	CodeLimit:            "limit",
	CodeInvalidConfig:    "invalid config",
	CodeInvalidSchema:    "invalid schema",
	CodeInvalidValue:     "invalid value",
	CodeAlreadyExists:    "already exists",
	CodeNoSuchTable:      "no such table",
	CodeNoSuchColumn:     "no such column",
	CodeConstraint:       "constraint",
	CodeBindings:         "bindings",
	CodeUnsupported:      "unsupported",
	CodeSyntax:           "syntax",
	CodeInternal:         "internal",
}

// String returns a human-readable name for the status code.
func (c Code) String() string {
	if uint64(c) < uint64(len(codeNames)) && codeNames[c] != "" {
		return codeNames[c]
	}
	return fmt.Sprintf("unknown code %d", uint32(c))
}

// Error reports a failed Krylite operation. Detail is the raw OS error code
// for CodeStorage and CodeIndeterminate, or the SQL byte offset for CodeSyntax.
type Error struct {
	Op     string
	Code   Code
	Detail uint32
}

func (e *Error) Error() string {
	return fmt.Sprintf("krylite %s: %s (code %d, detail %d)", e.Op, e.Code, e.Code, e.Detail)
}
