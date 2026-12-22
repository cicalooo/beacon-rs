package library

import (
	"context"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"beacon/internal/store"
)

// waitFor polls cond until it returns true or the timeout elapses.
func waitFor(t *testing.T, cond func() bool, timeout time.Duration, msg string) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if cond() {
			return
		}
		time.Sleep(30 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for: %s", msg)
}

func TestWatcherRealtimeChanges(t *testing.T) {
	dir := t.TempDir()
	movies := filepath.Join(dir, "movies")
	if err := os.MkdirAll(movies, 0o755); err != nil {
		t.Fatal(err)
	}
	write(t, filepath.Join(movies, "Existing.mp4"))

	st, err := store.Open(filepath.Join(dir, "beacon.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { st.Close() })

	roots := []Root{{Name: "Movies", Path: movies}}
	ix := NewIndexer(st, roots, discardLog())
	if err := ix.FullScan(context.Background()); err != nil {
		t.Fatal(err)
	}

	var changes atomic.Int32
	w := NewWatcher(st, roots, 80*time.Millisecond, discardLog(), func() { changes.Add(1) }, nil)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() { _ = w.Run(ctx) }()
	time.Sleep(300 * time.Millisecond) // let initial watches establish

	has := func(p string) func() bool {
		return func() bool { _, err := st.Get(p); return err == nil }
	}
	gone := func(p string) func() bool {
		return func() bool { _, err := st.Get(p); return err != nil }
	}

	// 1. New file appears in real time.
	newFile := filepath.Join(movies, "New Movie.mp4")
	write(t, newFile)
	waitFor(t, has(newFile), 4*time.Second, "New Movie.mp4 to be indexed")

	// 2. New subdirectory with a file (created after watch is established).
	sub := filepath.Join(movies, "Series")
	if err := os.Mkdir(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	waitFor(t, has(sub), 4*time.Second, "Series subdir to be indexed")
	deep := filepath.Join(sub, "Ep1.mkv")
	write(t, deep)
	waitFor(t, has(deep), 4*time.Second, "Ep1.mkv inside the new subdir to be indexed")

	// 3. A whole pre-populated folder moved in atomically (e.g. copying a movie
	//    folder in one operation). indexTree must index its contents.
	staging := filepath.Join(dir, "staging")
	if err := os.MkdirAll(staging, 0o755); err != nil {
		t.Fatal(err)
	}
	write(t, filepath.Join(staging, "Feature.mp4"))
	moved := filepath.Join(movies, "Dropped")
	if err := os.Rename(staging, moved); err != nil {
		t.Fatal(err)
	}
	waitFor(t, has(filepath.Join(moved, "Feature.mp4")), 4*time.Second, "file inside a moved-in folder to be indexed")

	// 4. Delete a file -> removed from the index.
	if err := os.Remove(newFile); err != nil {
		t.Fatal(err)
	}
	waitFor(t, gone(newFile), 4*time.Second, "deleted file to be removed from the index")

	// 5. Delete a whole subdirectory -> its subtree is removed.
	if err := os.RemoveAll(sub); err != nil {
		t.Fatal(err)
	}
	waitFor(t, gone(deep), 4*time.Second, "file under a deleted subdir to be removed (subtree prune)")

	if changes.Load() == 0 {
		t.Error("onChange was never called despite multiple library changes")
	}

	// The original file must still be present throughout — nothing destructive.
	if _, err := st.Get(filepath.Join(movies, "Existing.mp4")); err != nil {
		t.Error("pre-existing file was lost during watch activity")
	}
}

// Pending settle timers must not survive the watcher. They used to fire after
// Server.Run had closed the database, writing to a closed handle and logging a
// burst of failures on every shutdown.
func TestWatcherStopsSettleTimersOnShutdown(t *testing.T) {
	dir := t.TempDir()
	movies := filepath.Join(dir, "movies")
	if err := os.MkdirAll(movies, 0o755); err != nil {
		t.Fatal(err)
	}

	st, err := store.Open(filepath.Join(dir, "beacon.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { st.Close() })

	roots := []Root{{Name: "Movies", Path: movies}}
	// A long settle delay guarantees the timer is still pending at shutdown.
	w := NewWatcher(st, roots, 10*time.Second, discardLog(), nil, nil)

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { defer close(done); _ = w.Run(ctx) }()
	time.Sleep(300 * time.Millisecond)

	write(t, filepath.Join(movies, "Pending.mp4"))
	waitFor(t, func() bool {
		w.mu.Lock()
		defer w.mu.Unlock()
		return len(w.timers) > 0
	}, 4*time.Second, "a settle timer to be armed")

	cancel()
	select {
	case <-done:
	case <-time.After(4 * time.Second):
		t.Fatal("watcher did not stop")
	}

	w.mu.Lock()
	n := len(w.timers)
	w.mu.Unlock()
	if n != 0 {
		t.Errorf("%d settle timers still armed after shutdown — they would fire against a closed store", n)
	}
}

// A directory that is renamed away must release the watches on its descendants,
// not just on itself.
func TestWatcherReleasesDescendantWatches(t *testing.T) {
	dir := t.TempDir()
	movies := filepath.Join(dir, "movies")
	nested := filepath.Join(movies, "Show", "Season 1")
	if err := os.MkdirAll(nested, 0o755); err != nil {
		t.Fatal(err)
	}

	st, err := store.Open(filepath.Join(dir, "beacon.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { st.Close() })

	roots := []Root{{Name: "Movies", Path: movies}}
	w := NewWatcher(st, roots, 80*time.Millisecond, discardLog(), nil, nil)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() { _ = w.Run(ctx) }()
	time.Sleep(300 * time.Millisecond)

	watchedCount := func() int {
		w.wmu.Lock()
		defer w.wmu.Unlock()
		return len(w.watched)
	}
	if watchedCount() < 3 { // movies, Show, Season 1
		t.Fatalf("expected watches on the nested tree, got %d", watchedCount())
	}

	if err := os.RemoveAll(filepath.Join(movies, "Show")); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return watchedCount() == 1 }, 4*time.Second,
		"descendant watches to be released, leaving only the root")
}

func TestWatcherIgnoresHiddenFilesAndDirs(t *testing.T) {
	dir := t.TempDir()
	movies := filepath.Join(dir, "movies")
	if err := os.MkdirAll(movies, 0o755); err != nil {
		t.Fatal(err)
	}

	st, err := store.Open(filepath.Join(dir, "beacon.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { st.Close() })

	roots := []Root{{Name: "Movies", Path: movies}}
	w := NewWatcher(st, roots, 60*time.Millisecond, discardLog(), nil, nil)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() { _ = w.Run(ctx) }()
	time.Sleep(250 * time.Millisecond)

	hiddenFile := filepath.Join(movies, ".hidden.mp4")
	write(t, hiddenFile)
	hiddenDir := filepath.Join(movies, ".Recycle")
	if err := os.MkdirAll(hiddenDir, 0o755); err != nil {
		t.Fatal(err)
	}
	write(t, filepath.Join(hiddenDir, "Deleted.mp4"))

	visibleFile := filepath.Join(movies, "Visible.mp4")
	write(t, visibleFile)

	waitFor(t, func() bool {
		_, err := st.Get(visibleFile)
		return err == nil
	}, 4*time.Second, "visible file to be indexed")

	if _, err := st.Get(hiddenFile); err == nil {
		t.Error("hidden file was wrongly indexed by watcher")
	}
	if _, err := st.Get(filepath.Join(hiddenDir, "Deleted.mp4")); err == nil {
		t.Error("file inside hidden directory was wrongly indexed by watcher")
	}
}

func TestWatcherRefreshesSidecarsInRealTime(t *testing.T) {
	dir := t.TempDir()
	movies := filepath.Join(dir, "movies")
	if err := os.MkdirAll(movies, 0o755); err != nil {
		t.Fatal(err)
	}
	movie := filepath.Join(movies, "Movie.mp4")
	write(t, movie)

	st, err := store.Open(filepath.Join(dir, "beacon.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { st.Close() })

	roots := []Root{{Name: "Movies", Path: movies}}
	ix := NewIndexer(st, roots, discardLog())
	if err := ix.FullScan(context.Background()); err != nil {
		t.Fatal(err)
	}

	w := NewWatcher(st, roots, 60*time.Millisecond, discardLog(), nil, nil)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() { _ = w.Run(ctx) }()
	time.Sleep(250 * time.Millisecond)

	sub := filepath.Join(movies, "Movie.en.srt")
	poster := filepath.Join(movies, "poster.jpg")
	write(t, sub)
	write(t, poster)

	waitFor(t, func() bool {
		it, err := st.Get(movie)
		return err == nil && it.SubPath == sub && it.ArtPath == poster
	}, 4*time.Second, "sidecar subtitle and poster to attach in real time")

	if err := os.Remove(sub); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(poster); err != nil {
		t.Fatal(err)
	}

	waitFor(t, func() bool {
		it, err := st.Get(movie)
		return err == nil && it.SubPath == "" && it.ArtPath == ""
	}, 4*time.Second, "removed sidecar subtitle and poster to clear in real time")
}
