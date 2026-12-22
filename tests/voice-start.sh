#!/bin/bash
set -eu
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cp start.sh "$dir/"
cd "$dir"
export DISCORD_TOKEN=test VOSK_MODEL_PATH=test-model
unset VOICE_ENABLED VOSK_URL GEMINI_API_KEY
cat > bot <<'BOT'
#!/bin/bash
if [[ -n "${GEMINI_API_KEY:-}" ]]; then echo google >target; exit 0; fi
printf '%s' "${VOSK_URL:-off}" >target
BOT
chmod +x bot
cat > asr_server.py <<'PY'
import os, sys
assert sys.argv[1] == "test-model"
assert os.environ["VOSK_SERVER_INTERFACE"] == "127.0.0.1"
assert "DISCORD_TOKEN" not in os.environ
open("started", "w").close()
PY
GEMINI_API_KEY=test bash start.sh
[[ $(cat target) == google && ! -f started ]]
VOICE_ENABLED=false VOSK_URL=ws://old GEMINI_API_KEY=test bash start.sh
[[ $(cat target) == off && ! -f started ]]
# Both substitutes exit immediately. The supervisor must stop with them.
status=0
bash start.sh || status=$?
[[ $status == 1 ]]
for i in {1..50}; do
    [[ -f started && $(cat target) == ws://127.0.0.1:2700 ]] && exit 0
    sleep 0.02
done
exit 1
