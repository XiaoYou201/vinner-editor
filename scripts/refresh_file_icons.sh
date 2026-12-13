#!/usr/bin/env bash
# Clears macOS icon caches so Finder shows current document icons, e.g. after making
# Vinner Editor the default app for a file type Finder had already drawn. Asks for your
# password once; Finder and the Dock restart.
set -euo pipefail

sudo rm -rf /Library/Caches/com.apple.iconservices.store
sudo find /private/var/folders/ \( -name com.apple.dock.iconcache -o -name com.apple.iconservices \) \
    -prune -exec rm -rf {} + 2>/dev/null || true
sudo killall iconservicesd 2>/dev/null || true
killall iconservicesagent 2>/dev/null || true
sleep 2
killall Dock Finder 2>/dev/null || true
echo "Icon caches cleared; Finder will redraw file icons over the next few seconds."
