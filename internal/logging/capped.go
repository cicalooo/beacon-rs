package logging

import (
	"io"
	"os"
)

// maxLogSize keeps beacon.log from filling the NAS's small system partition.
const maxLogSize = 5 << 20

// cappedFile starts the file over when the next line would take it past max.
// The start scripts give stdout and stderr the same open file, so both carry on
// from the top together. The dashboard still has the latest lines (see Ring).
type cappedFile struct {
	f   *os.File
	max int64
}

func (c cappedFile) Write(p []byte) (int, error) {
	if info, err := c.f.Stat(); err == nil && info.Size()+int64(len(p)) > c.max {
		if c.f.Truncate(0) == nil {
			_, _ = c.f.Seek(0, io.SeekStart)
			_, _ = c.f.WriteString("(log started over: it reached its size limit)\n")
		}
	}
	return c.f.Write(p)
}

// capped limits f only if it's a file that started out empty, give or take the
// line nohup may print first. A terminal, a pipe, or a file with someone's older
// output in it is left alone.
func capped(f *os.File, max int64) io.Writer {
	info, err := f.Stat()
	if err != nil || !info.Mode().IsRegular() || info.Size() > 1024 {
		return f
	}
	return cappedFile{f, max}
}
