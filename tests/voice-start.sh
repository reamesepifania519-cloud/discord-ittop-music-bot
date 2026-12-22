#!/bin/bash
set -eu
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cp start.sh "$dir/"
cd "$dir"
unset VOICE_ENABLED GEMINI_API_KEY
cat > bot <<'BOT'
#!/bin/bash
if [[ -n "${GEMINI_API_KEY:-}" ]]; then echo live; else echo off; fi
BOT
chmod +x bot
[[ $(GEMINI_API_KEY=test bash start.sh | tail -1) == live ]]
[[ $(VOICE_ENABLED=false GEMINI_API_KEY=test bash start.sh | tail -1) == off ]]
[[ $(bash start.sh | tail -1) == off ]]
