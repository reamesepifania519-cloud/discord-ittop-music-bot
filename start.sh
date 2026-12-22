#!/bin/bash
set -eu

case "${VOICE_ENABLED:-true}" in
    false|0) unset GEMINI_API_KEY ;;
    true|1) ;;
    *) echo 'VOICE_ENABLED must be true or false' >&2; exit 1 ;;
esac
GEMINI_API_KEY=${GEMINI_API_KEY:-}
if [[ -n "${GEMINI_API_KEY//[[:space:]]/}" ]]; then
    echo "Голосовые команды включены (Gemini 3.1 Flash Live Preview)"
else
    echo "Голосовые команды выключены"
fi
exec ./bot
