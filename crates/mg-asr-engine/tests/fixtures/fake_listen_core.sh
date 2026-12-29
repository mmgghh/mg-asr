#!/usr/bin/env bash
# Test fixture for ChildBackend. Never used in production.
set -u

dir="${1%/*}"
base="${1##*/}"

# Record argv and pid so tests can verify exact invocation and fresh child per session.
if [ -d "$dir" ]; then
  printf '%s\n' "$@" >> "$dir/args.log"
  printf '%s\n' "$$" >> "$dir/pids.log"
  echo "$$" > "$dir/child.pid"
fi

mode=""
case "$1" in
  *fail*) mode="fail" ;;
  *sleep*) mode="sleep" ;;
  *partial*) mode="partial" ;;
esac
if [ -n "${FAKE_LISTEN_CORE_MODE:-}" ]; then
  mode="$FAKE_LISTEN_CORE_MODE"
fi

case "$mode" in
  fail)
    cat >/dev/null
    echo "fake child exiting nonzero" >&2
    exit 7
    ;;
  sleep)
    # Replace the shell process so cancel/timeout kills and reaps this exact PID.
    exec sleep 60
    ;;
esac

# Default mode consumes raw f32le stdin and streams events only after EOF.
cat > "$dir/stdin.bin"
printf '\n'
printf '  \n'
printf '%s\n' '[{"type":"commit","words":[{"text":"hello","start":0.0016,"end":0.1234},{"text":"world","start":0.2,"end":0.3,"join":true}]}]'
printf '\n'
printf '%s\n' '[{"type":"eou","at":0.4567,"p":0.875}]'
if [ "$mode" = "partial" ]; then
  printf '%s\n' '[{"type":"partial","open":[{"text":"open","start":0.5,"end":0.6}],"tail":[{"text":"tail","start":0.6,"end":0.7,"join":true}]}]'
  printf '%s\n' '[{"type":"replace","words":[{"text":"replaced","start":0.0,"end":0.1}]}]'
fi
printf '%s' '[{"type":"commit","words":[{"text":"again","start":1.2344,"end":1.2346,"join":false}]}]'
