package logging

import (
	"context"
	"fmt"
	"log/slog"
	"strings"
	"sync"
	"time"
)

type scopedAttr struct {
	group string
	attr  slog.Attr
}

// Ring is a slog.Handler that keeps the most recent log lines in memory (for
// display in the admin dashboard) while delegating to an inner handler for
// normal output.
type Ring struct {
	inner  slog.Handler
	buf    *ringBuffer
	attrs  []scopedAttr
	groups []string
}

type ringBuffer struct {
	mu    sync.Mutex
	lines []string
	head  int
	count int
}

// NewRing wraps inner, retaining up to max recent formatted lines.
func NewRing(inner slog.Handler, max int) *Ring {
	if max < 1 {
		max = 200
	}
	return &Ring{
		inner: inner,
		buf:   &ringBuffer{lines: make([]string, max)},
	}
}

func (r *Ring) Enabled(ctx context.Context, l slog.Level) bool { return r.inner.Enabled(ctx, l) }

func (r *Ring) Handle(ctx context.Context, rec slog.Record) error {
	r.buf.add(formatRecord(rec, r.attrs, r.groups))
	return r.inner.Handle(ctx, rec)
}

func (r *Ring) WithAttrs(attrs []slog.Attr) slog.Handler {
	if len(attrs) == 0 {
		return r
	}
	prefix := strings.Join(r.groups, ".")
	merged := make([]scopedAttr, len(r.attrs), len(r.attrs)+len(attrs))
	copy(merged, r.attrs)
	for _, a := range attrs {
		merged = append(merged, scopedAttr{group: prefix, attr: a})
	}
	groups := make([]string, len(r.groups))
	copy(groups, r.groups)
	return &Ring{inner: r.inner.WithAttrs(attrs), buf: r.buf, attrs: merged, groups: groups}
}

func (r *Ring) WithGroup(name string) slog.Handler {
	if name == "" {
		return r
	}
	groups := make([]string, len(r.groups), len(r.groups)+1)
	copy(groups, r.groups)
	groups = append(groups, name)
	attrs := make([]scopedAttr, len(r.attrs))
	copy(attrs, r.attrs)
	return &Ring{inner: r.inner.WithGroup(name), buf: r.buf, attrs: attrs, groups: groups}
}

// Lines returns a copy of the retained log lines, oldest first.
func (r *Ring) Lines() []string { return r.buf.snapshot() }

func (b *ringBuffer) add(line string) {
	b.mu.Lock()
	defer b.mu.Unlock()
	if len(b.lines) == 0 {
		return
	}
	idx := (b.head + b.count) % len(b.lines)
	b.lines[idx] = line
	if b.count < len(b.lines) {
		b.count++
	} else {
		b.head = (b.head + 1) % len(b.lines)
	}
}

func (b *ringBuffer) snapshot() []string {
	b.mu.Lock()
	defer b.mu.Unlock()
	out := make([]string, b.count)
	for i := 0; i < b.count; i++ {
		out[i] = b.lines[(b.head+i)%len(b.lines)]
	}
	return out
}

func formatRecord(rec slog.Record, prefixAttrs []scopedAttr, groups []string) string {
	var sb strings.Builder
	sb.WriteString(rec.Time.Format(time.RFC3339))
	sb.WriteString(" ")
	sb.WriteString(rec.Level.String())
	sb.WriteString(" ")
	sb.WriteString(rec.Message)
	for _, sa := range prefixAttrs {
		writeAttr(&sb, sa.group, sa.attr)
	}
	recPrefix := strings.Join(groups, ".")
	rec.Attrs(func(a slog.Attr) bool {
		writeAttr(&sb, recPrefix, a)
		return true
	})
	return sb.String()
}

func writeAttr(sb *strings.Builder, group string, a slog.Attr) {
	if a.Equal(slog.Attr{}) {
		return
	}
	if a.Value.Kind() == slog.KindGroup {
		subGroup := a.Key
		if group != "" && subGroup != "" {
			subGroup = group + "." + subGroup
		} else if subGroup == "" {
			subGroup = group
		}
		for _, sub := range a.Value.Group() {
			writeAttr(sb, subGroup, sub)
		}
		return
	}
	key := a.Key
	if group != "" && key != "" {
		key = group + "." + key
	}
	fmt.Fprintf(sb, " %s=%v", key, a.Value.Any())
}
