#!/usr/bin/env bash
# Test fixture for mg-asr file CLI tests. Never used in production.
# Args from ChildBackend: <en-fa.tzf> <silero_vad.onnx> <lang> <threads> <beam>.
set -u

model_dir="${1%/*}"
lang="${3:-en}"
mode="${FAKE_LISTEN_CORE_MODE:-}"

# Consume raw f32le PCM until EOF, then emit JSON event arrays one per line.
cat > "$model_dir/stdin.bin"
printf '%s\n' "$@" > "$model_dir/child-args.log"

case "$mode" in
  fail)
    printf '%s\n' '[{"type":"commit","words":[{"text":"SENTINEL_TRANSCRIPT_4C9E","start":0.0,"end":0.1,"join":false}]}]'
    printf '%s\n' 'fake child failure SENTINEL_TRANSCRIPT_4C9E' >&2
    exit 7
    ;;
  sentinel)
    printf '%s\n' '[{"type":"commit","words":[{"text":"prefix","start":0.0,"end":0.1,"join":false},{"text":"SENTINEL_TRANSCRIPT_4C9E","start":0.1,"end":0.2,"join":false}]}]'
    printf '%s\n' '[{"type":"eou","at":0.2,"p":0.99}]'
    printf '%s\n' '[{"type":"commit","words":[{"text":"suffix","start":0.25,"end":0.35,"join":false}]}]'
    ;;
  multi)
    # Segment 0 closes on the commit after EOU; segment 1 is open until Transcript::finish.
    # Partials must never become raw words and must be cleared by commit/finish.
    printf '%s\n' '[{"type":"commit","words":[{"text":"first","start":0.0,"end":0.1,"join":false}]}]'
    printf '%s\n' '[{"type":"eou","at":0.1,"p":0.99}]'
    printf '%s\n' '[{"type":"commit","words":[{"text":"segment","start":0.1,"end":0.2,"join":false}]}]'
    printf '%s\n' '[{"type":"partial","open":[{"text":"partialonly","start":0.2,"end":0.25}],"tail":[]}]'
    printf '%s\n' '[{"type":"commit","words":[{"text":"tail","start":0.2,"end":0.3,"join":false}]}]'
    printf '%s\n' '[{"type":"commit","words":[{"text":"words","start":0.3,"end":0.4,"join":false}]}]'
    printf '%s\n' '[{"type":"partial","open":[{"text":"uncommitted","start":0.4,"end":0.5}],"tail":[]}]'
    ;;
  *)
    if [ "$lang" = "fa" ]; then
      printf '%s\n' '[{"type":"commit","words":[{"text":"سلام","start":0.0,"end":0.12,"join":false},{"text":"دنیا","start":0.12,"end":0.24,"join":false}]}]'
      printf '%s\n' '[{"type":"eou","at":0.24,"p":0.95}]'
      printf '%s\n' '[{"type":"commit","words":[{"text":"كتاب","start":0.26,"end":0.4,"join":false}]}]'
    else
      printf '%s\n' '[{"type":"commit","words":[{"text":"hello","start":0.0016,"end":0.1234,"join":false},{"text":"world","start":0.2,"end":0.3,"join":false}]}]'
      printf '\n'
      printf '%s\n' '[{"type":"eou","at":0.31,"p":0.95}]'
      printf '%s\n' '[{"type":"commit","words":[{"text":"again","start":0.31,"end":0.4567,"join":false}]}]'
    fi
    ;;
esac
