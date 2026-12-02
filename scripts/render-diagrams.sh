#!/bin/bash
# Render docs/diagrams/*.excalidraw to SVG with a local Kroki Excalidraw
# server. The .excalidraw files are the source; edit them at
# https://excalidraw.com (File > Open), save, and run this script.
#
#   docker run --rm -p 127.0.0.1:8004:8004 yuzutech/kroki-excalidraw
#   scripts/render-diagrams.sh

set -euo pipefail
cd "$(dirname "$0")/../docs/diagrams"
RENDERER="${EXCALIDRAW_RENDERER:-http://127.0.0.1:8004}"

for src in *.excalidraw; do
    curl -fsS --data-binary "@$src" -H 'Content-Type: text/plain' \
        "$RENDERER" -o "${src%.excalidraw}.svg"
    echo "rendered ${src%.excalidraw}.svg"
done
