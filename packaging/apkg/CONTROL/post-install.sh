#!/bin/sh
PKG_PATH=/usr/local/AppCentral/Beacon
KEEP="${APKG_TEMP_DIR:-/tmp}/beacon-keep"
RUN_USER="${BEACON_USER:-beacon}"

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

# Create the unprivileged service user if running as root on ADM.
if [ "$(id -u)" -eq 0 ] && ! id "$RUN_USER" >/dev/null 2>&1; then
    if command -v adduser >/dev/null 2>&1; then
        adduser -S -D -H "$RUN_USER" >/dev/null 2>&1 || true
    elif command -v useradd >/dev/null 2>&1; then
        useradd --system --no-create-home --shell /sbin/nologin "$RUN_USER" >/dev/null 2>&1 || true
    fi
fi
exit 0
