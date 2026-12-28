#!/usr/bin/env bash
# Phase 0 system-audio (sink monitor) capability probe (Task 0.3).
#
# Prints default sink/source and monitor sources, then captures one second of
# 16 kHz mono s16le audio from @DEFAULT_MONITOR@ or the native default-sink
# monitor (<default-sink>.monitor) through the Pulse/PipeWire audio server.
#
# Invariants:
#   - NEVER uses raw ALSA (no arecord, no hw:/plughw: targets).
#   - NEVER silently falls back to recording the microphone when monitor
#     enumeration/targeting is unavailable.
#   - Never hangs: every external query/capture command runs under `timeout`.
#
# Exit codes:
#   0  default sink/source + monitor sources listed AND 1 s (32000 bytes) captured
#   1  partial or failed (see key=value summary and stderr diagnostics)
#   2  usage error (including raw-ALSA target rejection)

set -u
set -o pipefail

PROGRAM="audio-probe.sh"
DEFAULT_MONITOR="@DEFAULT_MONITOR@"
RATE=16000
CHANNELS=1
BYTES_PER_SAMPLE=2
TARGET_BYTES=$((RATE * CHANNELS * BYTES_PER_SAMPLE))

usage() {
    cat <<EOF
Usage: ${PROGRAM} [OPTIONS]

Print default sink/source and monitor sources, then capture one second of
16 kHz mono s16le system audio from ${DEFAULT_MONITOR} (or <default-sink>.monitor).
Uses PulseAudio/PipeWire tools only; raw ALSA is never used.

Options:
  -t, --target <TARGET>       Capture target (Pulse monitor name for parecord,
                              or PipeWire node target for pw-record).
                              Default: ${DEFAULT_MONITOR} then <default-sink>.monitor.
      --recorder <RECORDER>   auto | parecord | pw-record (default: auto)
  -o, --output-dir <DIR>      Directory for captured files
                              (default: fresh mktemp dir under \$TMPDIR or /tmp)
      --capture-window <SEC>  Capture command timeout window in seconds before
                              extracting the 1-second (32000-byte) slice
                              (default: 2, allows stream startup latency)
  -h, --help                  Show this help and exit 0

Outputs:
  <output-dir>/monitor-raw.s16le   raw capture window
  <output-dir>/monitor-1s.s16le    exact 32000-byte 1-second slice (16 kHz mono s16le)

Exit codes:
  0  info queries and 1-second monitor capture both succeeded (PASS)
  1  partial or failed (capture ok but pactl listing incomplete -> PARTIAL; otherwise FAIL)
  2  invalid arguments or raw ALSA target rejected
EOF
}

TARGET=""
RECORDER="auto"
OUT_DIR=""
CAPTURE_WINDOW=2

while [ $# -gt 0 ]; do
    case "$1" in
        -t|--target)
            if [ $# -lt 2 ]; then
                echo "ERROR: $1 requires an argument" >&2
                exit 2
            fi
            TARGET="$2"
            shift 2
            ;;
        --recorder)
            if [ $# -lt 2 ]; then
                echo "ERROR: $1 requires an argument" >&2
                exit 2
            fi
            RECORDER="$2"
            shift 2
            ;;
        -o|--output-dir)
            if [ $# -lt 2 ]; then
                echo "ERROR: $1 requires an argument" >&2
                exit 2
            fi
            OUT_DIR="$2"
            shift 2
            ;;
        --capture-window)
            if [ $# -lt 2 ]; then
                echo "ERROR: $1 requires an argument" >&2
                exit 2
            fi
            CAPTURE_WINDOW="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "ERROR: unknown argument '$1' (use --help)" >&2
            exit 2
            ;;
    esac
done

case "$RECORDER" in
    auto|parecord|pw-record) ;;
    *)
        echo "ERROR: --recorder must be auto, parecord, or pw-record (got '$RECORDER')" >&2
        exit 2
        ;;
esac

case "$CAPTURE_WINDOW" in
    ''|*[!0-9]*)
        echo "ERROR: --capture-window must be a positive integer (got '$CAPTURE_WINDOW')" >&2
        exit 2
        ;;
esac
if [ "$CAPTURE_WINDOW" -lt 1 ]; then
    echo "ERROR: --capture-window must be >= 1 second" >&2
    exit 2
fi

# Reject raw ALSA device strings: system audio must come from the audio server.
case "$TARGET" in
    hw:*|plughw:*|alsahw:*|sysdefault*)
        echo "ERROR: raw ALSA target '$TARGET' is forbidden; use ${DEFAULT_MONITOR}, <sink>.monitor, or a PipeWire node target" >&2
        exit 2
        ;;
esac

have_cmd() {
    command -v "$1" >/dev/null 2>&1
}

report_tool() {
    local name="$1"
    local hint="$2"
    if have_cmd "$name"; then
        echo "tool ${name}: FOUND ($(command -v "$name"))"
    else
        echo "tool ${name}: MISSING ($hint)"
        echo "DIAGNOSTIC: missing tool '$name' ($hint)" >&2
    fi
}

echo "=== mg-asr audio-probe diagnostics ==="
echo "date=$(date -Iseconds 2>/dev/null || date)"
echo "env XDG_CURRENT_DESKTOP=${XDG_CURRENT_DESKTOP:-<unset>} XDG_SESSION_TYPE=${XDG_SESSION_TYPE:-<unset>} WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-<unset>} DISPLAY=${DISPLAY:-<unset>}"

report_tool pactl "install 'pulseaudio-utils'; required for Pulse default sink/source and monitor list"
report_tool parecord "install 'pulseaudio-utils'; preferred monitor capture tool"
report_tool pw-record "install 'pipewire-bin'; PipeWire native capture tool"
report_tool wpctl "install 'wireplumber'; native PipeWire device status fallback"
report_tool timeout "install 'coreutils'; bounds command/capture duration"

INFO_OK=1
PACTL_OK=0
DEFAULT_SINK=""

echo "=== default sink/source and monitor sources ==="
if have_cmd pactl; then
    if have_cmd timeout; then
        PACTL_INFO=$(timeout 5s pactl info 2>&1)
        info_rc=$?
    else
        PACTL_INFO=$(pactl info 2>&1)
        info_rc=$?
    fi
    if [ "$info_rc" -eq 0 ] && [ -n "$PACTL_INFO" ]; then
        PACTL_OK=1
        DEFAULT_SINK=$(printf '%s\n' "$PACTL_INFO" | awk -F': *' '/^Default Sink:/ {print $2; exit}')
        DEFAULT_SOURCE=$(printf '%s\n' "$PACTL_INFO" | awk -F': *' '/^Default Source:/ {print $2; exit}')
        echo "default_sink=${DEFAULT_SINK:-<unknown>}"
        echo "default_source=${DEFAULT_SOURCE:-<unknown>}"
        echo "--- pactl info ---"
        printf '%s\n' "$PACTL_INFO"
        echo "--- end pactl info ---"
        if [ -z "$DEFAULT_SINK" ] || [ -z "$DEFAULT_SOURCE" ]; then
            echo "DIAGNOSTIC: could not parse Default Sink/Default Source from 'pactl info' output" >&2
            INFO_OK=0
        fi
    else
        echo "DIAGNOSTIC: pactl is present but 'pactl info' failed (rc=${info_rc}): ${PACTL_INFO}" >&2
        echo "default_sink=<query-failed>"
        echo "default_source=<query-failed>"
        INFO_OK=0
    fi

    if [ "$PACTL_OK" -eq 1 ]; then
        if have_cmd timeout; then
            SINKS_OUT=$(timeout 5s pactl list short sinks 2>&1)
            sinks_rc=$?
            SOURCES_OUT=$(timeout 5s pactl list short sources 2>&1)
            sources_rc=$?
        else
            SINKS_OUT=$(pactl list short sinks 2>&1)
            sinks_rc=$?
            SOURCES_OUT=$(pactl list short sources 2>&1)
            sources_rc=$?
        fi

        echo "--- pactl list short sinks ---"
        if [ "$sinks_rc" -eq 0 ]; then
            printf '%s\n' "$SINKS_OUT"
        else
            echo "DIAGNOSTIC: 'pactl list short sinks' failed (rc=${sinks_rc}): ${SINKS_OUT}" >&2
            INFO_OK=0
        fi
        echo "--- end sinks ---"

        echo "--- monitor sources ---"
        if [ "$sources_rc" -eq 0 ]; then
            MONITORS=$(printf '%s\n' "$SOURCES_OUT" | awk '{print $2}' | grep -E '\.monitor$' || true)
            if [ -n "$MONITORS" ]; then
                printf '%s\n' "$MONITORS" | sed 's/^/monitor_source=/'
            else
                echo "monitor_source=<none-listed>"
                echo "DIAGNOSTIC: no '.monitor' sources listed by pactl (check default sink and module-always-sink)" >&2
                INFO_OK=0
            fi
            echo "--- full source list ---"
            printf '%s\n' "$SOURCES_OUT"
            echo "--- end monitor sources ---"
        else
            echo "monitor_source=<query-failed>"
            echo "DIAGNOSTIC: 'pactl list short sources' failed (rc=${sources_rc}): ${SOURCES_OUT}" >&2
            INFO_OK=0
        fi

        if [ -n "$DEFAULT_SINK" ]; then
            echo "native_sink_monitor_target=${DEFAULT_SINK}.monitor"
        fi
        echo "pulse_default_monitor_alias=${DEFAULT_MONITOR}"
    fi
else
    INFO_OK=0
    echo "default_sink=<pactl-missing>"
    echo "default_source=<pactl-missing>"
    echo "monitor_sources=<pactl-missing>"
    echo "DIAGNOSTIC: cannot query Pulse default sink/source or monitor sources without 'pactl' (install 'pulseaudio-utils')." >&2
    if have_cmd wpctl; then
        echo "--- wpctl status (native fallback info only, not Pulse monitor list) ---"
        if have_cmd timeout; then
            timeout 5s wpctl status 2>&1 || echo "DIAGNOSTIC: wpctl status failed (rc=$?)" >&2
        else
            wpctl status 2>&1 || echo "DIAGNOSTIC: wpctl status failed (rc=$?)" >&2
        fi
        echo "--- end wpctl status ---"
    fi
fi

echo "=== monitor capture (16 kHz mono s16le, never raw ALSA) ==="
if ! have_cmd timeout; then
    echo "DIAGNOSTIC: 'timeout' is required to bound capture duration safely; aborting capture." >&2
    echo "info_complete=false"
    echo "RESULT: FAIL (missing timeout)"
    exit 1
fi

if [ -z "$OUT_DIR" ]; then
    TMP_BASE="${TMPDIR:-/tmp}"
    OUT_DIR=$(mktemp -d "${TMP_BASE%/}/mg-asr-audio-probe.XXXXXX" 2>/dev/null) || {
        echo "DIAGNOSTIC: mktemp failed under ${TMP_BASE}" >&2
        echo "info_complete=false"
        echo "RESULT: FAIL (output directory creation failed)"
        exit 1
    }
else
    if ! mkdir -p "$OUT_DIR" 2>/dev/null; then
        echo "DIAGNOSTIC: cannot create output directory '$OUT_DIR'" >&2
        echo "info_complete=false"
        echo "RESULT: FAIL (output directory creation failed)"
        exit 1
    fi
fi
echo "output_dir=${OUT_DIR}"

# Decide which recorder to use.
CHOSEN_RECORDER=""
if [ "$RECORDER" = "parecord" ]; then
    if have_cmd parecord; then
        CHOSEN_RECORDER="parecord"
    else
        echo "DIAGNOSTIC: requested recorder 'parecord' is missing (install 'pulseaudio-utils')" >&2
        echo "RESULT: FAIL (parecord missing)"
        exit 1
    fi
elif [ "$RECORDER" = "pw-record" ]; then
    if have_cmd pw-record; then
        CHOSEN_RECORDER="pw-record"
    else
        echo "DIAGNOSTIC: requested recorder 'pw-record' is missing (install 'pipewire-bin')" >&2
        echo "RESULT: FAIL (pw-record missing)"
        exit 1
    fi
else
    if have_cmd parecord; then
        CHOSEN_RECORDER="parecord"
    elif have_cmd pw-record; then
        CHOSEN_RECORDER="pw-record"
    else
        echo "DIAGNOSTIC: neither 'parecord' nor 'pw-record' is installed; cannot capture audio (install 'pulseaudio-utils' for parecord or 'pipewire-bin' for pw-record)" >&2
        echo "RESULT: FAIL (no capture tool)"
        exit 1
    fi
fi
echo "recorder=${CHOSEN_RECORDER}"

# Build ordered list of candidate monitor targets.
CANDIDATES=""
if [ -n "$TARGET" ]; then
    CANDIDATES="$TARGET"
elif [ "$CHOSEN_RECORDER" = "parecord" ]; then
    CANDIDATES="$DEFAULT_MONITOR"
    if [ -n "$DEFAULT_SINK" ]; then
        CANDIDATES="${CANDIDATES}
${DEFAULT_SINK}.monitor"
    fi
else
    # pw-record without explicit --target: never guess and accidentally record
    # the default microphone source. Require an explicit monitor target.
    echo "DIAGNOSTIC: 'pw-record' needs an explicit monitor --target when parecord/pactl monitor names are unavailable; refusing to record the default source (could be a microphone). Re-run with --target <monitor-source-node> or install 'pulseaudio-utils' (parecord)." >&2
    echo "RESULT: FAIL (no safe monitor target for pw-record)"
    exit 1
fi

RAW_FILE="${OUT_DIR}/monitor-raw.s16le"
SLICE_FILE="${OUT_DIR}/monitor-1s.s16le"
CAPTURE_OK=0
USED_TARGET=""
USED_CMD=""

while IFS= read -r cand; do
    [ -n "$cand" ] || continue
    # Guard each candidate against raw ALSA strings too.
    case "$cand" in
        hw:*|plughw:*|alsahw:*|sysdefault*)
            echo "DIAGNOSTIC: skipping raw ALSA candidate '$cand'" >&2
            continue
            ;;
    esac

    rm -f "$RAW_FILE"
    echo "attempting capture target='${cand}' via ${CHOSEN_RECORDER} (${CAPTURE_WINDOW}s window, rate=${RATE} channels=${CHANNELS} format=s16le)"

    if [ "$CHOSEN_RECORDER" = "parecord" ]; then
        USED_CMD="timeout --signal=INT --kill-after=2s ${CAPTURE_WINDOW}s parecord --device=${cand} --rate=${RATE} --channels=${CHANNELS} --format=s16le --file-format=raw ${RAW_FILE}"
        timeout --signal=INT --kill-after=2s "${CAPTURE_WINDOW}s" \
            parecord --device="$cand" --rate="$RATE" --channels="$CHANNELS" \
            --format=s16le --file-format=raw "$RAW_FILE" >"${OUT_DIR}/capture.stderr" 2>&1
        rc=$?
    else
        USED_CMD="timeout --signal=INT --kill-after=2s ${CAPTURE_WINDOW}s pw-record --rate=${RATE} --channels=${CHANNELS} --format=s16 --target=${cand} --raw ${RAW_FILE}"
        timeout --signal=INT --kill-after=2s "${CAPTURE_WINDOW}s" \
            pw-record --rate="$RATE" --channels="$CHANNELS" --format=s16 \
            --target="$cand" --raw "$RAW_FILE" >"${OUT_DIR}/capture.stderr" 2>&1
        rc=$?
    fi

    bytes=0
    if [ -f "$RAW_FILE" ]; then
        bytes=$(wc -c <"$RAW_FILE" | tr -d '[:space:]')
    fi
    echo "capture_exit_code=${rc} captured_bytes=${bytes} raw_file=${RAW_FILE}"
    if [ -s "${OUT_DIR}/capture.stderr" ]; then
        echo "--- capture stderr ---"
        sed 's/^/  /' "${OUT_DIR}/capture.stderr"
        echo "--- end capture stderr ---"
    fi

    # timeout returns 124 when it had to signal a still-running recorder; audio
    # captured before SIGINT is still valid as long as enough bytes were written.
    if [ "$bytes" -ge "$TARGET_BYTES" ] && { [ "$rc" -eq 0 ] || [ "$rc" -eq 124 ] || [ "$rc" -eq 130 ] || [ "$rc" -eq 143 ]; }; then
        USED_TARGET="$cand"
        CAPTURE_OK=1
        break
    fi
    echo "DIAGNOSTIC: target '${cand}' did not yield >=${TARGET_BYTES} bytes of s16le audio (rc=${rc}, bytes=${bytes})" >&2
done <<EOF_CANDIDATES
$CANDIDATES
EOF_CANDIDATES

if [ "$CAPTURE_OK" -eq 1 ]; then
    # Extract exact first second: 16000 * 1 * 2 = 32000 bytes.
    dd if="$RAW_FILE" of="$SLICE_FILE" bs="$TARGET_BYTES" count=1 status=none
    dd_rc=$?
    slice_bytes=0
    if [ -f "$SLICE_FILE" ]; then
        slice_bytes=$(wc -c <"$SLICE_FILE" | tr -d '[:space:]')
    fi
    if [ "$dd_rc" -eq 0 ] && [ "$slice_bytes" -eq "$TARGET_BYTES" ]; then
        echo "capture_target=${USED_TARGET}"
        echo "capture_tool=${CHOSEN_RECORDER}"
        echo "capture_command=${USED_CMD}"
        echo "capture_1s_file=${SLICE_FILE}"
        echo "capture_1s_bytes=${slice_bytes}"
        echo "info_complete=$([ "$INFO_OK" -eq 1 ] && echo true || echo false)"
        if [ "$INFO_OK" -eq 1 ]; then
            echo "RESULT: PASS"
            exit 0
        else
            echo "RESULT: PARTIAL (capture ok; default sink/source or monitor source listing incomplete)"
            exit 1
        fi
    fi
    echo "DIAGNOSTIC: failed to slice exact 1-second file (dd rc=${dd_rc}, bytes=${slice_bytes})" >&2
fi

echo "info_complete=$([ "$INFO_OK" -eq 1 ] && echo true || echo false)"
echo "RESULT: FAIL (monitor capture did not produce one second of audio)"
exit 1
