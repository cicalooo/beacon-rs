package store

import (
	"encoding/json"
	"errors"
	"path/filepath"
	"testing"
)

func rec(kind, key, value string) SyncRecord {
	return SyncRecord{Kind: kind, Key: key, Value: json.RawMessage(value)}
}

func TestSyncTwoTVs(t *testing.T) {
	s, err := Open(filepath.Join(t.TempDir(), "beacon.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()

	start, recs, _, err := s.SyncChanges(0, 10)
	if err != nil || start.Epoch == "" || start.Rev != 0 || len(recs) != 0 {
		t.Fatalf("empty store: %+v %v %v", start, recs, err)
	}

	afterA, err := s.SyncPush(start, []SyncRecord{rec("settings", "theme", `"A"`), rec("playback", "f1", `{"pos":1}`)})
	if err != nil || afterA.Rev != 2 {
		t.Fatalf("push A: %+v %v", afterA, err)
	}

	// The second TV has not seen A's write, so its push must be refused, not win.
	if _, err := s.SyncPush(start, []SyncRecord{rec("settings", "theme", `"B"`)}); !errors.Is(err, ErrSyncConflict) {
		t.Fatalf("stale push: err = %v, want ErrSyncConflict", err)
	}

	// Overwriting and deleting move records to the end of the history.
	afterB, err := s.SyncPush(afterA, []SyncRecord{rec("settings", "theme", `null`)})
	if err != nil {
		t.Fatal(err)
	}
	_, recs, more, err := s.SyncChanges(afterA.Rev, 10)
	if err != nil || more || len(recs) != 1 || string(recs[0].Value) != "null" || recs[0].Rev != afterB.Rev {
		t.Fatalf("changes since A: %+v more=%v err=%v", recs, more, err)
	}

	// Paging returns every record exactly once.
	_, page1, more, _ := s.SyncChanges(0, 1)
	if !more || len(page1) != 1 {
		t.Fatalf("page 1: %+v more=%v", page1, more)
	}
	_, page2, more, _ := s.SyncChanges(page1[0].Rev, 1)
	if more || len(page2) != 1 || page2[0].Key == page1[0].Key {
		t.Fatalf("page 2: %+v more=%v", page2, more)
	}
}

func TestSyncEpochSurvivesReopenButNotRecreation(t *testing.T) {
	dir := t.TempDir()
	epoch := func(name string) string {
		s, err := Open(filepath.Join(dir, name))
		if err != nil {
			t.Fatal(err)
		}
		defer s.Close()
		st, _, _, err := s.SyncChanges(0, 1)
		if err != nil {
			t.Fatal(err)
		}
		return st.Epoch
	}
	first := epoch("a.db")
	if again := epoch("a.db"); again != first {
		t.Errorf("epoch changed on reopen: %q -> %q", first, again)
	}
	if other := epoch("b.db"); other == first {
		t.Error("a new database reused the old epoch")
	}
}
