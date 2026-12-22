package logging

import (
	"io"
	"log/slog"
	"strings"
	"testing"
)

func TestRingWrapAroundAndOrder(t *testing.T) {
	ring := NewRing(slog.NewTextHandler(io.Discard, nil), 3)
	log := slog.New(ring)

	for _, msg := range []string{"one", "two", "three", "four", "five"} {
		log.Info(msg)
	}

	lines := ring.Lines()
	if len(lines) != 3 {
		t.Fatalf("got %d lines, want 3", len(lines))
	}
	want := []string{"three", "four", "five"}
	for i, w := range want {
		if !strings.Contains(lines[i], w) {
			t.Errorf("line %d = %q, want %q", i, lines[i], w)
		}
	}
}

func TestRingPreservesWithAttrsAndWithGroup(t *testing.T) {
	ring := NewRing(slog.NewTextHandler(io.Discard, nil), 10)
	base := slog.New(ring)
	child := base.With("comp", "ssdp").WithGroup("net").With("iface", "eth0")
	child.Info("ready", "port", 1900)

	lines := ring.Lines()
	if len(lines) != 1 {
		t.Fatalf("got %d lines, want 1", len(lines))
	}
	for _, want := range []string{"comp=ssdp", "net.iface=eth0", "net.port=1900"} {
		if !strings.Contains(lines[0], want) {
			t.Errorf("line %q missing %q", lines[0], want)
		}
	}
}
