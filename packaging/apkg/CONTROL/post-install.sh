#!/bin/sh
PKG_PATH=/usr/local/AppCentral/Beacon
KEEP="${APKG_TEMP_DIR:-/tmp}/beacon-keep"

# Ensure the binary and helper scripts are executable after extraction.
chmod +x "$PKG_PATH/beacon" "$PKG_PATH/beaconctl.sh" 2>/dev/null

# Put back what pre-install.sh set aside. A fresh install has nothing to restore.
if [ -f "$KEEP/beacon.toml" ]; then
    if cp -Rp "$KEEP/." "$PKG_PATH/"; then
        rm -rf "$KEEP"
    else
        echo "Beacon: could not restore the previous settings; they are in $KEEP" >&2
    fi
fi
exit 0
