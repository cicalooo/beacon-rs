package apkg

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"beacon/internal/config"
)

const installDir = "/usr/local/AppCentral/Beacon"

// runScript runs a CONTROL script against pkg instead of the real install directory.
func runScript(t *testing.T, name, pkg, tmp string) {
	t.Helper()
	src, err := os.ReadFile(filepath.Join("CONTROL", name))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(src), "PKG_PATH="+installDir+"\n") {
		t.Fatalf("%s no longer sets PKG_PATH=%s", name, installDir)
	}
	cmd := exec.Command("sh", "-c", strings.ReplaceAll(string(src), installDir, pkg))
	cmd.Env = append(os.Environ(), "APKG_TEMP_DIR="+tmp)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("%s: %v\n%s", name, err, out)
	}
}

func write(t *testing.T, path, content string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestUpdateKeepsSettingsAndDatabase(t *testing.T) {
	pkg, tmp := filepath.Join(t.TempDir(), "Beacon"), t.TempDir()
	saved := map[string]string{
		"beacon.toml":        "saved folders and server ID",
		"data/beacon.db":     "db",
		"data/beacon.db-wal": "wal",
	}
	for name, content := range saved {
		write(t, filepath.Join(pkg, name), content)
	}
	write(t, filepath.Join(pkg, "data/thumbs/a.jpg"), "thumb")

	runScript(t, "pre-install.sh", pkg, tmp)
	if err := os.RemoveAll(pkg); err != nil { // what ADM does
		t.Fatal(err)
	}
	write(t, filepath.Join(pkg, "beacon.example.toml"), "new example")
	runScript(t, "post-install.sh", pkg, tmp)

	for name, want := range saved {
		if got, err := os.ReadFile(filepath.Join(pkg, name)); err != nil || string(got) != want {
			t.Errorf("%s after the update = %q, %v; want %q", name, got, err, want)
		}
	}
	if left, _ := os.ReadDir(tmp); len(left) != 0 {
		t.Errorf("update left %v behind", left)
	}
}

func TestFreshInstallHasNoFolders(t *testing.T) {
	pkg, tmp := filepath.Join(t.TempDir(), "Beacon"), t.TempDir()
	// Left over from an update that never finished: must not come back as someone's settings
	write(t, filepath.Join(tmp, "beacon-keep/beacon.toml"), "stale")

	runScript(t, "pre-install.sh", pkg, tmp)
	example, err := os.ReadFile("../../beacon.example.toml")
	if err != nil {
		t.Fatal(err)
	}
	write(t, filepath.Join(pkg, "beacon.example.toml"), string(example))
	runScript(t, "post-install.sh", pkg, tmp)
	cfgPath := filepath.Join(pkg, "beacon.toml")
	if _, err := os.Stat(cfgPath); !os.IsNotExist(err) {
		t.Fatalf("fresh install already has a config: %v", err)
	}

	write(t, cfgPath, string(example)) // what start-stop.sh does on first start
	cfg, err := config.Load(cfgPath)
	if err != nil {
		t.Fatal(err)
	}
	if len(cfg.Library.Folders) != 0 {
		t.Errorf("fresh install watches %v, want nothing", cfg.Library.Folders)
	}
}
