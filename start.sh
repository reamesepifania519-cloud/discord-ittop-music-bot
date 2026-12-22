#!/bin/bash
set -eu

case "${VOICE_ENABLED:-true}" in
    false|0) unset VOSK_URL GEMINI_API_KEY; echo "Голосовые команды выключены" ;;
    true|1)
        GEMINI_API_KEY=${GEMINI_API_KEY:-}
        if [[ -n "${GEMINI_API_KEY//[[:space:]]/}" ]]; then
            echo "Голосовые команды включены (Gemini 3.1 Flash Live Preview)"
        elif [[ -z "${VOSK_URL:-}" && -n "${DISCORD_TOKEN:-}" ]]; then
            export VOSK_URL=ws://127.0.0.1:2700
            env -i PATH="$PATH" HOME=/tmp OPENBLAS_NUM_THREADS=1 VOSK_SERVER_INTERFACE=127.0.0.1 \
                python3 -B asr_server.py "$VOSK_MODEL_PATH" &
            echo "Голосовые команды включены (локальный Vosk)"
            ./bot &
            # Exit with the first failed process so Railway can restart the container.
            wait -n
            exit 1
        fi ;;
    *) echo 'VOICE_ENABLED must be true or false' >&2; exit 1 ;;
esac
exec ./bot
