#!/bin/sh
# ADM replaces the whole app folder on an update. Set aside what must survive it:
# the config (folders, server ID) and the database (library, Harbor sync records).
# Losing the server ID makes TVs treat Beacon as a different server.
PKG_PATH=/usr/local/AppCentral/Beacon
KEEP="${APKG_TEMP_DIR:-/tmp}/beacon-keep"

rm -rf "$KEEP"
[ -f "$PKG_PATH/beacon.toml" ] || exit 0

# The database must not change while it is copied.
[ -f "$PKG_PATH/CONTROL/start-stop.sh" ] && sh "$PKG_PATH/CONTROL/start-stop.sh" stop

# Stopping the update beats wiping the settings, so a failed copy is an error.
# Thumbnails are left out: they can be large and Beacon makes them again.
mkdir -p "$KEEP/data" && cp -p "$PKG_PATH/beacon.toml" "$KEEP/" || exit 1
for f in "$PKG_PATH"/data/beacon.db*; do
    [ -f "$f" ] || continue
    cp -p "$f" "$KEEP/data/" || exit 1
done
exit 0
