#!/bin/sh
# Side-by-side differential check comparing Go Beacon (/home/user/Projects/beacon)
# against Rust Beacon-RS (/home/user/Projects/beacon-rs) on identical libraries,
# plus cross-version SQLite DB interop and RSS comparison.
set -eu

repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
go_repo=/home/user/Projects/beacon
tmp=$(mktemp -d -t beacon-diff-XXXXXX)
go_pid=""
rs_pid=""
cleanup() {
    [ -n "$go_pid" ] && kill "$go_pid" 2>/dev/null || true
    [ -n "$rs_pid" ] && kill "$rs_pid" 2>/dev/null || true
    wait 2>/dev/null || true
    rm -rf "$tmp"
}
trap cleanup EXIT

echo "==> Building Go Beacon into $tmp/beacon-go (reference repo untouched)"
(cd "$go_repo" && go build -o "$tmp/beacon-go" ./cmd/beacon)
echo "==> Building Rust Beacon-RS (release)"
(cd "$repo" && cargo build --release -p beacon)
cp "$repo/target/release/beacon" "$tmp/beacon-rs"

# Prepare identical media tree with old mtime so write_settle_delay doesn't skip it.
mkdir -p "$tmp/media/Movies/Action" "$tmp/go-data" "$tmp/rs-data"
printf '0123456789ABCDEF' > "$tmp/media/Movies/Sample.mp4"
printf '1\n00:00:01,000 --> 00:00:02,000\nHi\n' > "$tmp/media/Movies/Sample.srt"
printf 'fakeimg' > "$tmp/media/Movies/poster.jpg"
printf 'audio' > "$tmp/media/Movies/Track.mp3"
printf 'nested' > "$tmp/media/Movies/Action/Boom.mkv"
touch -d '10 minutes ago' "$tmp/media/Movies/Sample.mp4" "$tmp/media/Movies/Sample.srt" "$tmp/media/Movies/poster.jpg" "$tmp/media/Movies/Track.mp3" "$tmp/media/Movies/Action/Boom.mkv"

write_cfg() {
    path=$1 port=$2 data=$3
    cat > "$path" <<EOF
[server]
friendly_name = "Diff & Beacon"
uuid = "11111111-2222-3333-4444-555555555555"
interface = "127.0.0.1"
http_port = $port
data_dir = "$data"

[library]
allowed_parents = ["$tmp"]

[[library.folders]]
name = "Movies"
path = "$tmp/media/Movies"

[index]
workers = 1
reconcile_interval = "1h"
integrity_interval = "0s"
write_settle_delay = "3s"

[meta]
ffprobe_path = "/nonexistent-ffprobe"
ffmpeg_path = "/nonexistent-ffmpeg"

[log]
level = "warn"
format = "text"
EOF
}

go_port=18322
rs_port=18323
write_cfg "$tmp/go.toml" "$go_port" "$tmp/go-data"
write_cfg "$tmp/rs.toml" "$rs_port" "$tmp/rs-data"

"$tmp/beacon-go" -config "$tmp/go.toml" > "$tmp/go.log" 2>&1 &
go_pid=$!
"$tmp/beacon-rs" -config "$tmp/rs.toml" > "$tmp/rs.log" 2>&1 &
rs_pid=$!

wait_ready() {
    url=$1
    for _ in $(seq 1 50); do
        curl -sf "$url/admin/api/status" >/dev/null && return 0
        sleep 0.1
    done
    echo "server failed to start: $url" >&2
    exit 1
}

wait_ready "http://127.0.0.1:$go_port"
wait_ready "http://127.0.0.1:$rs_port"
# Wait for initial scan + enricher on both.
for _ in $(seq 1 40); do
    g=$(curl -sf "http://127.0.0.1:$go_port/admin/api/status" | grep -o '"librarySize":[0-9]*' | cut -d: -f2)
    r=$(curl -sf "http://127.0.0.1:$rs_port/admin/api/status" | grep -o '"librarySize":[0-9]*' | cut -d: -f2)
    [ "${g:-0}" -ge 5 ] && [ "${r:-0}" -ge 5 ] && break
    sleep 0.2
done

echo "==> Running Python differential checks & DB interop"
python3 - "$go_port" "$rs_port" "$tmp" <<'PY'
import json, re, subprocess, sys, time, urllib.error, urllib.request
import xml.etree.ElementTree as ET

go_port, rs_port, tmp = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
go_base = f"http://127.0.0.1:{go_port}"
rs_base = f"http://127.0.0.1:{rs_port}"

def req(url, method="GET", headers=None, data=None):
    r = urllib.request.Request(url, data=data, headers=headers or {}, method=method)
    try:
        with urllib.request.urlopen(r, timeout=5) as resp:
            return resp.status, {k.lower(): v for k, v in resp.headers.items()}, resp.read()
    except urllib.error.HTTPError as e:
        return e.code, {k.lower(): v for k, v in e.headers.items()}, e.read()

def soap_post(base, path, action, body):
    hdr = {
        "Content-Type": 'text/xml; charset="utf-8"',
        "SOAPAction": f'"{action}"',
    }
    return req(base + path, "POST", hdr, body.encode())

def norm_xml(s):
    return re.sub(r"\s+", " ", s.decode() if isinstance(s, bytes) else s).strip()

# 1. rootDesc.xml + ConnectionManager SCPD exact parity + Content-Length check
for path in ["/rootDesc.xml", "/scpd/ConnectionManager.xml"]:
    gs, gh, gb = req(go_base + path)
    rs, rh, rb = req(rs_base + path)
    assert gs == rs == 200, f"{path}: {gs} vs {rs}"
    assert "transfer-encoding" not in rh and "content-length" in rh and int(rh["content-length"]) == len(rb), f"RS chunked on {path}: {rh}"
    assert norm_xml(gb) == norm_xml(rb), f"XML mismatch on {path}:\nGO: {norm_xml(gb)}\nRS: {norm_xml(rb)}"

# 2. ContentDirectory SCPD (RS intentionally adds Search)
gs, gh, gb = req(go_base + "/scpd/ContentDirectory.xml")
rs, rh, rb = req(rs_base + "/scpd/ContentDirectory.xml")
assert gs == rs == 200 and "transfer-encoding" not in rh and int(rh["content-length"]) == len(rb)
assert b"<name>Search</name>" in rb and b"<name>Browse</name>" in rb

# 3. GetSortCapabilities & GetSearchCapabilities (intentional delta)
for action, want_go, want_rs in [
    ("GetSortCapabilities", "dc:title", "dc:title"),
    ("GetSearchCapabilities", "", "dc:title,upnp:class"),
]:
    env = f'<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action} xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"/></s:Body></s:Envelope>'
    gs, gh, gb = soap_post(go_base, "/ctl/ContentDirectory", f"urn:schemas-upnp-org:service:ContentDirectory:1#{action}", env)
    rs, rh, rb = soap_post(rs_base, "/ctl/ContentDirectory", f"urn:schemas-upnp-org:service:ContentDirectory:1#{action}", env)
    assert gs == rs == 200 and "transfer-encoding" not in rh and "content-length" in rh
    assert f">{want_go}<" in gb.decode() or (want_go == "" and "<SearchCaps></SearchCaps>" in gb.decode())
    assert f">{want_rs}<" in rb.decode()

# 4. ConnectionManager GetProtocolInfo parity
cm_env = '<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetProtocolInfo xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1"/></s:Body></s:Envelope>'
gs, _, gb = soap_post(go_base, "/ctl/ConnectionManager", "urn:schemas-upnp-org:service:ConnectionManager:1#GetProtocolInfo", cm_env)
rs, _, rb = soap_post(rs_base, "/ctl/ConnectionManager", "urn:schemas-upnp-org:service:ConnectionManager:1#GetProtocolInfo", cm_env)
assert gs == rs == 200 and norm_xml(gb) == norm_xml(rb), f"CM mismatch:\nGO: {gb}\nRS: {rb}"

# 5. Browse root + Movies (with SOAP Header + descending sort)
def browse(base, oid, flag="BrowseDirectChildren", sort="", hdr=""):
    env = f'<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">{hdr}<s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>{oid}</ObjectID><BrowseFlag>{flag}</BrowseFlag><Filter>*</Filter><StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount><SortCriteria>{sort}</SortCriteria></u:Browse></s:Body></s:Envelope>'
    s, h, b = soap_post(base, "/ctl/ContentDirectory", "urn:schemas-upnp-org:service:ContentDirectory:1#Browse", env)
    assert s == 200 and "transfer-encoding" not in h and "content-length" in h, f"Browse failed {s}: {b}"
    root = ET.fromstring(b)
    res_el = [e for e in root.iter() if e.tag.endswith("Result")][0]
    return ET.fromstring(res_el.text)

go_root = browse(go_base, "0", hdr='<s:Header><x xmlns="urn:test">1</x></s:Header>')
rs_root = browse(rs_base, "0", hdr='<s:Header><x xmlns="urn:test">1</x></s:Header>')
go_mid = [e for e in go_root.iter() if e.tag.endswith("container")][0].attrib["id"]
rs_mid = [e for e in rs_root.iter() if e.tag.endswith("container")][0].attrib["id"]
assert go_mid == rs_mid, f"root folder ID mismatch: {go_mid} vs {rs_mid}"

go_desc = [e.text for e in browse(go_base, go_mid, sort="-dc:title").iter() if e.tag.endswith("title")]
rs_desc = [e.text for e in browse(rs_base, rs_mid, sort="-dc:title").iter() if e.tag.endswith("title")]
assert go_desc == rs_desc, f"DESC browse mismatch: {go_desc} vs {rs_desc}"

# 6. Bonus Search test on Rust
search_env = '<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:Search xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ContainerID>0</ContainerID><SearchCriteria>dc:title contains "sample"</SearchCriteria><Filter>*</Filter><StartingIndex>0</StartingIndex><RequestedCount>10</RequestedCount><SortCriteria></SortCriteria></u:Search></s:Body></s:Envelope>'
rs, _, rb = soap_post(rs_base, "/ctl/ContentDirectory", "urn:schemas-upnp-org:service:ContentDirectory:1#Search", search_env)
assert rs == 200 and b"Sample" in rb, f"Search failed: {rs} {rb}"

# 7. Range streaming parity + HEAD + DLNA headers + GENA SUBSCRIBE
rs_movies = browse(rs_base, rs_mid)
sample_url = None
for item in rs_movies.iter():
    if item.tag.endswith("item"):
        title = [c.text for c in item if c.tag.endswith("title")][0]
        if title == "Sample":
            sample_url = [c.text for c in item if c.tag.endswith("res")][0]
assert sample_url
gs, gh, gb = req(sample_url.replace(str(rs_port), str(go_port)), headers={"Range": "bytes=2-5"})
rs, rh, rb = req(sample_url, headers={"Range": "bytes=2-5"})
assert gs == rs == 206 and gb == rb == b"2345", f"Range mismatch: {gs}/{gb} vs {rs}/{rb}"
assert rh.get("accept-ranges") == "bytes"
assert "contentfeatures.dlna.org" in rh

gs, gh, _ = req(go_base + "/evt/ContentDirectory", method="SUBSCRIBE")
rs, rh, _ = req(rs_base + "/evt/ContentDirectory", method="SUBSCRIBE")
assert gs == rs == 200
assert "sid" in rh and "timeout" in rh

# 8. Dashboard HTML, Status JSON keys, CSRF guards
_, _, gh = req(go_base + "/")
_, _, rh = req(rs_base + "/")
assert gh == rh, "dashboard HTML differs"
gst = json.loads(req(go_base + "/admin/api/status")[2])
rst = json.loads(req(rs_base + "/admin/api/status")[2])
assert set(gst.keys()) == set(rst.keys()), f"status keys differ: {set(gst)} vs {set(rst)}"
assert gst["librarySize"] == rst["librarySize"], f"librarySize differs: {gst['librarySize']} vs {rst['librarySize']}"

for hdr, want in [
    ({"Origin": "http://evil.example", "Content-Type": "text/plain"}, 403),
    ({"Origin": "null"}, 403),
    ({"Content-Type": "text/plain"}, 415),
]:
    assert req(go_base + "/admin/api/folders", "POST", hdr, b'{"path":"/"}')[0] == want
    assert req(rs_base + "/admin/api/folders", "POST", hdr, b'{"path":"/"}')[0] == want

# 9. Harbor sync parity (pull/push/409/tombstone)
for base in (go_base, rs_base):
    s, _, b = req(base + "/admin/api/sync?since=0")
    assert s == 200
    st = json.loads(b)
    assert st["rev"] == 0 and st["records"] == []
    payload = json.dumps({"epoch": st["epoch"], "rev": 0, "records": [{"kind": "settings", "key": "k1", "value": {"a": 1}}]}).encode()
    s, _, b = req(base + "/admin/api/sync", "POST", {"Content-Type": "application/json"}, payload)
    assert s == 200 and json.loads(b)["rev"] == 1
    assert req(base + "/admin/api/sync", "POST", {"Content-Type": "application/json"}, payload)[0] == 409
    del_p = json.dumps({"epoch": st["epoch"], "rev": 1, "records": [{"kind": "settings", "key": "k1", "value": None}]}).encode()
    s, _, b = req(base + "/admin/api/sync", "POST", {"Content-Type": "application/json"}, del_p)
    assert s == 200 and json.loads(b)["rev"] == 2

print("ALL HTTP/UPnP/DIDL/SYNC PARITY CHECKS PASSED")
PY

read_rss() {
    awk '/^VmRSS:/ {rss=$2} /^VmHWM:/ {hwm=$2} END {printf "VmRSS=%.2f MiB, VmHWM=%.2f MiB", rss/1024, hwm/1024}' "/proc/$1/status"
}
echo "==> Memory footprint (same library & workload):"
echo "    Go   Beacon:    $(read_rss "$go_pid")"
echo "    Rust Beacon-RS: $(read_rss "$rs_pid")"

# Stop both cleanly so SQLite WAL flushes, then verify cross-version DB interop.
kill -TERM "$go_pid" "$rs_pid"
wait "$go_pid" "$rs_pid" 2>/dev/null || true
go_pid=""
rs_pid=""

echo "==> Testing cross-version SQLite DB interop (Go DB -> Rust -> Go)"
cp "$tmp/go.toml" "$tmp/interop-rs.toml"
sed -i "s/http_port = $go_port/http_port = 18324/" "$tmp/interop-rs.toml"
"$tmp/beacon-rs" -config "$tmp/interop-rs.toml" > "$tmp/interop-rs.log" 2>&1 &
rs_pid=$!
wait_ready "http://127.0.0.1:18324"
python3 - <<'PY'
import json, urllib.request
base = "http://127.0.0.1:18324"
st = json.loads(urllib.request.urlopen(base + "/admin/api/sync?since=0").read())
assert st["rev"] == 2, f"Rust did not read Go sync rev=2: {st}"
p = json.dumps({"epoch": st["epoch"], "rev": 2, "records": [{"kind": "settings", "key": "from_rs", "value": True}]}).encode()
r = urllib.request.Request(base + "/admin/api/sync", data=p, headers={"Content-Type": "application/json"}, method="POST")
assert json.loads(urllib.request.urlopen(r).read())["rev"] == 3
PY
kill -TERM "$rs_pid"
wait "$rs_pid" 2>/dev/null || true
rs_pid=""

"$tmp/beacon-go" -config "$tmp/go.toml" > "$tmp/interop-go.log" 2>&1 &
go_pid=$!
wait_ready "http://127.0.0.1:$go_port"
python3 - "$go_port" <<'PY'
import json, sys, urllib.request
base = f"http://127.0.0.1:{sys.argv[1]}"
st = json.loads(urllib.request.urlopen(base + "/admin/api/sync?since=2").read())
assert st["rev"] == 3 and st["records"][0]["key"] == "from_rs", f"Go did not read Rust sync record: {st}"
print("CROSS-VERSION DB INTEROP PASSED (Go -> Rust -> Go)")
PY
