#!/bin/sh
for f in pipbar-logo.png crates/shell/res/smooth.ico crates/shell/res/pipbar-logo-64.bgra; do
  [ -f "$f" ] || base64 -d "$f.b64" > "$f"
done
