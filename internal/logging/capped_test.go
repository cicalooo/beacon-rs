package logging

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestCappedStartsOverAtTheLimit(t *testing.T) {
	path := filepath.Join(t.TempDir(), "beacon.log")
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	w := capped(f, 200)
	for range 50 {
		if _, err := w.Write([]byte("an old line\n")); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := w.Write([]byte("the newest line\n")); err != nil {
		t.Fatal(err)
	}
	got, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) > 200 || !strings.HasPrefix(string(got), "(log started over") || !strings.HasSuffix(string(got), "the newest line\n") {
		t.Fatalf("got %d bytes: %q", len(got), got)
	}
}

func TestCappedLeavesOlderOutputAlone(t *testing.T) {
	path := filepath.Join(t.TempDir(), "shared.log")
	older := strings.Repeat("someone else's line\n", 100)
	if err := os.WriteFile(path, []byte(older), 0o600); err != nil {
		t.Fatal(err)
	}
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if _, err := capped(f, 200).Write([]byte("ours\n")); err != nil {
		t.Fatal(err)
	}
	if got, _ := os.ReadFile(path); string(got) != older+"ours\n" {
		t.Fatalf("older output was changed, %d bytes left", len(got))
	}
}
