package main

import (
	"context"
	"database/sql"
	"fmt"
	"log"
	"net/url"
	"os"
	"path/filepath"
	"strings"

	_ "modernc.org/sqlite"
)

const put = `INSERT INTO readings(client, value) VALUES (?, ?)
ON CONFLICT(client) DO UPDATE SET value = excluded.value`

func run(filename string) error {
	path, err := filepath.Abs(filename)
	if err != nil {
		return err
	}
	path = filepath.ToSlash(path)
	if !strings.HasPrefix(path, "/") {
		path = "/" + path
	}
	uri := url.URL{Scheme: "file", Path: path, RawQuery: "mode=rw"}
	db, err := sql.Open("sqlite", uri.String())
	if err != nil {
		return err
	}
	defer db.Close()
	ctx := context.Background()
	conn, err := db.Conn(ctx)
	if err != nil {
		return err
	}
	defer conn.Close()
	for _, pragma := range []string{
		"PRAGMA busy_timeout = 5000", "PRAGMA synchronous = FULL",
		"PRAGMA foreign_keys = ON", "PRAGMA trusted_schema = OFF",
	} {
		if _, err := conn.ExecContext(ctx, pragma); err != nil {
			return err
		}
	}
	if err := write(ctx, conn, 42, true); err != nil {
		return err
	}
	if err := write(ctx, conn, 99, false); err != nil {
		return err
	}
	var value int
	if err := conn.QueryRowContext(ctx, "SELECT value FROM readings WHERE client = ?", "go").Scan(&value); err != nil {
		return err
	}
	if value != 42 {
		return fmt.Errorf("go: expected 42, found %d", value)
	}
	fmt.Printf("go = %d\n", value)
	return nil
}

func write(ctx context.Context, conn *sql.Conn, value int, commit bool) error {
	tx, err := conn.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	if _, err := tx.ExecContext(ctx, put, "go", value); err != nil {
		return err
	}
	if commit {
		return tx.Commit()
	}
	return tx.Rollback()
}

func main() {
	if len(os.Args) != 2 {
		log.Fatal("usage: go run . PATH")
	}
	if err := run(os.Args[1]); err != nil {
		log.Fatal(err)
	}
}
