package store

import (
	"crypto/rand"
	"database/sql"
	"encoding/json"
	"errors"
)

// SyncRecord is one value shared between Harbor TVs: a setting, a watch-history
// row, a playlist. Beacon never interprets it. A JSON null value marks a deletion.
type SyncRecord struct {
	Kind  string          `json:"kind"`
	Key   string          `json:"key"`
	Value json.RawMessage `json:"value"`
	Rev   int64           `json:"rev,omitempty"`
}

// SyncState identifies a point in the record history. Epoch changes when the
// database is recreated, which tells a TV that its remembered Rev is meaningless.
type SyncState struct {
	Epoch string `json:"epoch"`
	Rev   int64  `json:"rev"`
}

// ErrSyncConflict means another TV wrote since the caller last pulled.
var ErrSyncConflict = errors.New("store: sync state changed, pull again")

// ErrSyncFull means the push would exceed maxSyncRecords.
var ErrSyncFull = errors.New("store: too many sync records")

// maxSyncRecords stops an unauthenticated LAN peer from filling the NAS's small
// system partition. A real household is a few thousand records.
const maxSyncRecords = 50_000

// SyncChanges returns up to limit records written after since, oldest first.
// When more is true, call again with the last record's Rev.
func (s *Store) SyncChanges(since int64, limit int) (state SyncState, recs []SyncRecord, more bool, err error) {
	tx, err := s.db.Begin()
	if err != nil {
		return state, nil, false, err
	}
	defer tx.Rollback()
	if state, err = syncState(tx); err != nil {
		return state, nil, false, err
	}
	rows, err := tx.Query(
		`SELECT kind, key, value, rev FROM sync_records WHERE rev > ? ORDER BY rev LIMIT ?`, since, limit+1)
	if err != nil {
		return state, nil, false, err
	}
	defer rows.Close()
	recs = []SyncRecord{}
	for rows.Next() {
		var r SyncRecord
		var value string
		if err := rows.Scan(&r.Kind, &r.Key, &value, &r.Rev); err != nil {
			return state, nil, false, err
		}
		r.Value = json.RawMessage(value)
		recs = append(recs, r)
	}
	if err := rows.Err(); err != nil {
		return state, nil, false, err
	}
	rows.Close()
	if len(recs) > limit {
		recs, more = recs[:limit], true
	}
	return state, recs, more, tx.Commit()
}

// SyncPush stores recs if nothing changed since the caller's state, and returns
// the new state. Every record gets its own revision so SyncChanges can page.
func (s *Store) SyncPush(from SyncState, recs []SyncRecord) (SyncState, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return SyncState{}, err
	}
	defer tx.Rollback()
	state, err := syncState(tx)
	if err != nil {
		return state, err
	}
	if state != from {
		return state, ErrSyncConflict
	}
	for _, r := range recs {
		state.Rev++
		if _, err := tx.Exec(
			`INSERT INTO sync_records (kind, key, value, rev) VALUES (?, ?, ?, ?)
			 ON CONFLICT(kind, key) DO UPDATE SET value=excluded.value, rev=excluded.rev`,
			r.Kind, r.Key, string(r.Value), state.Rev); err != nil {
			return state, err
		}
	}
	var n int
	if err := tx.QueryRow(`SELECT COUNT(*) FROM sync_records`).Scan(&n); err != nil {
		return state, err
	}
	if n > maxSyncRecords {
		return state, ErrSyncFull
	}
	return state, tx.Commit()
}

// syncState reads the current state, creating the epoch on first use.
//
// The INSERT comes first on purpose: it takes SQLite's write lock up front. A
// transaction that reads and then writes fails with SQLITE_BUSY, which the busy
// timeout cannot retry, whenever a library scan commits in between.
func syncState(tx *sql.Tx) (SyncState, error) {
	var st SyncState
	if _, err := tx.Exec(`INSERT OR IGNORE INTO meta (key, value) VALUES ('sync_epoch', ?)`, rand.Text()); err != nil {
		return st, err
	}
	err := tx.QueryRow(`SELECT (SELECT value FROM meta WHERE key='sync_epoch'),
		(SELECT COALESCE(MAX(rev), 0) FROM sync_records)`).Scan(&st.Epoch, &st.Rev)
	return st, err
}
