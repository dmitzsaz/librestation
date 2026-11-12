#!/bin/sh
# Downloads the wake word models into ./wakeword (next to llmd):
#   «Ирина» — microWakeWord by droman42, CC BY-NC-SA 4.0
#   https://huggingface.co/droman42/microwakeword-irina-ru (personal, non-commercial use)
set -eu
mkdir -p wakeword
for f in irina.tflite irina.json; do
  curl -fsSL -o "wakeword/$f" "https://huggingface.co/droman42/microwakeword-irina-ru/resolve/main/$f"
done
echo "wakeword/irina.json ready"
