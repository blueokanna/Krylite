package krylite_test

import (
	"bytes"
	"errors"
	"math"
	"os"
	"path/filepath"
	"reflect"
	"sync"
	"testing"

	"github.com/blueokanna/Krylite/bridge/go"
)

func requireCode(t *testing.T, err error, code krylite.Code) *krylite.Error {
	t.Helper()
	var status *krylite.Error
	if !errors.As(err, &status) || status.Code != code {
		t.Fatalf("got %v, want Krylite code %v", err, code)
	}
	return status
}

func requireOK(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func cleanupConn(t *testing.T, conn *krylite.Conn) {
	t.Helper()
	t.Cleanup(func() { requireOK(t, conn.Close()) })
}

func TestValuesAndStatuses(t *testing.T) {
	conn, err := krylite.OpenMemory()
	requireOK(t, err)
	cleanupConn(t, conn)
	result, err := conn.Execute("CREATE TABLE items (id INTEGER PRIMARY KEY, ratio REAL, label TEXT, payload BLOB, note TEXT)")
	requireOK(t, err)
	if result.Kind != krylite.ResultChanges || result.Changes != 0 {
		t.Fatalf("unexpected CREATE result: %+v", result)
	}
	const insert = "INSERT INTO items VALUES (?, ?, ?, ?, ?)"
	_, err = conn.Execute(insert, krylite.Integer(1))
	requireCode(t, err, krylite.CodeBindings)
	_, err = conn.Execute(insert, krylite.Integer(1), krylite.Real(1.25), krylite.Text("\xff"), krylite.Blob(nil), krylite.Null())
	requireCode(t, err, krylite.CodeInvalidValue)
	_, err = conn.Execute("/* café */ SELECT @")
	if status := requireCode(t, err, krylite.CodeSyntax); status.Detail != uint32(len("/* café */ SELECT ")) {
		t.Fatalf("unexpected syntax byte offset: %d", status.Detail)
	}
	_, err = conn.Execute("SELECT id FROM missing")
	requireCode(t, err, krylite.CodeNoSuchTable)

	const text = "café\x00x"
	data := []byte{0, 0xff, 0x7f, 0}
	blob := krylite.Blob(data)
	data[1] = 0
	result, err = conn.Execute(insert, krylite.Integer(math.MinInt64), krylite.Real(1.25), krylite.Text(text), blob, krylite.Null())
	requireOK(t, err)
	if result.Kind != krylite.ResultChanges || result.Changes != 1 {
		t.Fatalf("unexpected INSERT result: %+v", result)
	}
	_, err = conn.Execute(insert, krylite.Integer(1), krylite.Real(-2), krylite.Text(""), krylite.Blob(nil), krylite.Value{})
	requireOK(t, err)
	_, err = conn.Execute(insert, krylite.Integer(2), krylite.Real(0), krylite.Null(), krylite.Null(), krylite.Text(""))
	requireOK(t, err)

	const selectSQL = "SELECT id, ratio, label, payload, note FROM items"
	empty, err := conn.Execute(selectSQL + " WHERE id = 3")
	requireOK(t, err)
	if empty.Kind != krylite.ResultRows || len(empty.Rows) != 0 || len(empty.Columns) != 5 {
		t.Fatalf("unexpected empty query result: %+v", empty)
	}
	result, err = conn.Execute(selectSQL + " ORDER BY id")
	requireOK(t, err)
	requireOK(t, conn.Close())
	_, err = conn.Execute(selectSQL)
	requireCode(t, err, krylite.CodeInvalidHandle)

	if result.Kind != krylite.ResultRows || len(result.Rows) != 3 || !reflect.DeepEqual(result.Columns, []string{"id", "ratio", "label", "payload", "note"}) {
		t.Fatalf("unexpected SELECT result: %+v", result)
	}
	first, second, third := result.Rows[0], result.Rows[1], result.Rows[2]
	if value, ok := first[0].Integer(); !ok || value != math.MinInt64 {
		t.Fatalf("unexpected integer: %v, %v", value, ok)
	}
	if value, ok := first[1].Real(); !ok || value != 1.25 {
		t.Fatalf("unexpected real: %v, %v", value, ok)
	}
	if value, ok := first[2].Text(); !ok || value != text {
		t.Fatalf("unexpected text: %q, %v", value, ok)
	}
	if value, ok := first[3].Blob(); !ok || !bytes.Equal(value, []byte{0, 0xff, 0x7f, 0}) {
		t.Fatalf("unexpected blob: %x, %v", value, ok)
	}
	if value, ok := second[2].Text(); !ok || value != "" {
		t.Fatalf("unexpected empty text: %q, %v", value, ok)
	}
	if value, ok := second[3].Blob(); !ok || value == nil || len(value) != 0 {
		t.Fatalf("unexpected empty blob: %#v, %v", value, ok)
	}
	for _, cell := range []krylite.Value{first[4], second[4], third[2], third[3]} {
		if cell.Kind() != krylite.KindNull {
			t.Fatalf("unexpected NULL value: %+v", cell)
		}
	}
}

func TestTransactionOwnership(t *testing.T) {
	conn, err := krylite.OpenMemory()
	requireOK(t, err)
	cleanupConn(t, conn)
	_, err = conn.Execute("CREATE TABLE items (id INTEGER PRIMARY KEY)")
	requireOK(t, err)
	const insert = "INSERT INTO items VALUES (?)"
	tx, err := conn.Begin()
	requireOK(t, err)
	_, err = conn.Begin()
	requireCode(t, err, krylite.CodeTransactionState)
	requireCode(t, conn.Checkpoint(), krylite.CodeTransactionState)

	var workers sync.WaitGroup
	for i := int64(1); i <= 8; i++ {
		workers.Add(1)
		go func(id int64) {
			defer workers.Done()
			result, err := tx.Execute(insert, krylite.Integer(id))
			if err != nil || result.Changes != 1 {
				t.Errorf("transaction insert %d: %+v, %v", id, result, err)
			}
			_, err = conn.Execute(insert, krylite.Integer(-id))
			var status *krylite.Error
			if !errors.As(err, &status) || status.Code != krylite.CodeTransactionState {
				t.Errorf("connection insert during transaction: %v", err)
			}
		}(i)
	}
	workers.Wait()
	alias := *tx
	sequence, err := alias.Commit()
	requireOK(t, err)
	if sequence == 0 {
		t.Fatal("commit returned no sequence")
	}

	next, err := conn.Begin()
	requireOK(t, err)
	_, err = tx.Execute(insert, krylite.Integer(9))
	requireCode(t, err, krylite.CodeTransactionState)
	requireCode(t, tx.Rollback(), krylite.CodeTransactionState)
	_, err = next.Execute(insert, krylite.Integer(10))
	requireOK(t, err)
	requireOK(t, next.Rollback())
	_, err = next.Commit()
	requireCode(t, err, krylite.CodeTransactionState)
	result, err := conn.Execute("SELECT id FROM items ORDER BY id")
	requireOK(t, err)
	if len(result.Rows) != 8 {
		t.Fatalf("unexpected committed row count: %d", len(result.Rows))
	}
	for i, row := range result.Rows {
		if value, ok := row[0].Integer(); !ok || value != int64(i+1) {
			t.Fatalf("unexpected row %d: %+v", i, row)
		}
	}
}

func TestDurableCheckpointAndClose(t *testing.T) {
	root, err := os.MkdirTemp(".", "krylite-test-")
	requireOK(t, err)
	t.Cleanup(func() { requireOK(t, os.RemoveAll(root)) })
	blockedPath := filepath.Join(root, "file")
	requireOK(t, os.WriteFile(blockedPath, nil, 0600))
	_, err = krylite.Open(blockedPath)
	if status := requireCode(t, err, krylite.CodeStorage); status.Detail == 0 {
		t.Fatal("storage error lost the native OS error code")
	}
	path := filepath.Join(root, "café")
	conn, err := krylite.Open(path)
	requireOK(t, err)
	cleanupConn(t, conn)
	_, err = conn.Execute("CREATE TABLE items (id INTEGER PRIMARY KEY)")
	requireOK(t, err)
	const insert = "INSERT INTO items VALUES (?)"
	_, err = conn.Execute(insert, krylite.Integer(1))
	requireOK(t, err)
	requireOK(t, conn.Checkpoint())
	tx, err := conn.Begin()
	requireOK(t, err)
	_, err = tx.Execute(insert, krylite.Integer(2))
	requireOK(t, err)

	alias := *conn
	done := make(chan error, 1)
	go func() { done <- alias.Close() }()
	_, execErr := tx.Execute(insert, krylite.Integer(3))
	if execErr != nil {
		requireCode(t, execErr, krylite.CodeTransactionState)
	}
	requireOK(t, <-done)
	requireOK(t, conn.Close())
	_, err = tx.Commit()
	requireCode(t, err, krylite.CodeTransactionState)

	reopened, err := krylite.Open(path)
	requireOK(t, err)
	cleanupConn(t, reopened)
	result, err := reopened.Execute("SELECT id FROM items")
	requireOK(t, err)
	if len(result.Rows) != 1 {
		t.Fatalf("unexpected durable rows: %+v", result.Rows)
	}
	if value, ok := result.Rows[0][0].Integer(); !ok || value != 1 {
		t.Fatalf("unexpected durable row: %+v", result.Rows[0])
	}
}
