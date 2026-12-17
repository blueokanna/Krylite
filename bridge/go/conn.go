// Package krylite provides typed, direct connections to the Krylite native engine.
package krylite

import "sync"

// Conn is one Krylite connection. Close must be called when it is no longer
// needed. Calls are safe to make concurrently. Its zero value is closed.
type Conn struct {
	state *connectionState
}

type connectionState struct {
	mu     sync.Mutex
	handle nativeHandle
	active *transactionState
}

// Tx owns the connection's transaction slot until Commit, Rollback, or
// Conn.Close. Calls are safe to make concurrently. Its zero value is inactive.
type Tx struct {
	state *transactionState
}

type transactionState struct {
	conn *connectionState
}

// Open opens or creates a durable database in a dedicated directory.
func Open(path string) (*Conn, error) {
	handle, err := openNative(path, false)
	if err != nil {
		return nil, err
	}
	return &Conn{state: &connectionState{handle: handle}}, nil
}

// OpenMemory opens an independent in-memory database.
func OpenMemory() (*Conn, error) {
	handle, err := openNative("", true)
	if err != nil {
		return nil, err
	}
	return &Conn{state: &connectionState{handle: handle}}, nil
}

// Close closes the connection and discards any active transaction. Repeated
// calls are safe.
func (c *Conn) Close() error {
	s := c.state
	if s == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.handle == 0 {
		return nil
	}
	err := s.handle.close()
	s.handle = 0
	s.active = nil
	return err
}

// Execute runs one SQL statement with positional parameters. Writes commit
// automatically. While a transaction is active, use Tx.Execute.
func (c *Conn) Execute(sql string, params ...Value) (Result, error) {
	return c.state.execute(nil, sql, params)
}

// Checkpoint checkpoints the database. It requires an idle connection.
func (c *Conn) Checkpoint() error {
	s := c.state
	if s == nil {
		return &Error{Op: "checkpoint", Code: CodeInvalidHandle}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if err := s.check("checkpoint", nil); err != nil {
		return err
	}
	return s.handle.checkpoint()
}

// Begin starts a transaction. While it is active, connection-level execution,
// checkpoint, and begin calls return CodeTransactionState.
func (c *Conn) Begin() (*Tx, error) {
	s := c.state
	if s == nil {
		return nil, &Error{Op: "begin", Code: CodeInvalidHandle}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if err := s.check("begin", nil); err != nil {
		return nil, err
	}
	if err := s.handle.begin(); err != nil {
		return nil, err
	}
	s.active = &transactionState{conn: s}
	return &Tx{state: s.active}, nil
}

// Execute runs one SQL statement with positional parameters in the transaction.
func (tx *Tx) Execute(sql string, params ...Value) (Result, error) {
	if tx.state == nil {
		return Result{}, &Error{Op: "execute", Code: CodeTransactionState}
	}
	return tx.state.conn.execute(tx.state, sql, params)
}

// Commit finishes the transaction and returns the committed sequence number.
// The transaction is finished even if the native commit returns an error.
func (tx *Tx) Commit() (uint64, error) {
	return tx.finish("commit")
}

// Rollback discards the transaction's changes and finishes it.
func (tx *Tx) Rollback() error {
	_, err := tx.finish("rollback")
	return err
}

func (tx *Tx) finish(op string) (uint64, error) {
	if tx.state == nil {
		return 0, &Error{Op: op, Code: CodeTransactionState}
	}
	s := tx.state.conn
	s.mu.Lock()
	defer s.mu.Unlock()
	if err := s.check(op, tx.state); err != nil {
		return 0, err
	}
	s.active = nil
	if op == "commit" {
		return s.handle.commit()
	}
	return 0, s.handle.rollback()
}

func (s *connectionState) execute(tx *transactionState, sql string, params []Value) (Result, error) {
	if s == nil {
		return Result{}, &Error{Op: "execute", Code: CodeInvalidHandle}
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if err := s.check("execute", tx); err != nil {
		return Result{}, err
	}
	return s.handle.execute(sql, params)
}

// check runs with s.mu held. Only the current owner can use the transaction.
func (s *connectionState) check(op string, tx *transactionState) error {
	if s.active != tx {
		return &Error{Op: op, Code: CodeTransactionState}
	}
	if s.handle == 0 {
		return &Error{Op: op, Code: CodeInvalidHandle}
	}
	return nil
}
