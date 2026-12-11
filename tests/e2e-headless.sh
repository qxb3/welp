#!/usr/bin/env bash
# End-to-end harness for welp animated wallpapers (and the still path it
# must not regress), run against a *headless sway* compositor:
#
#   sway (headless, 2×1280×720 outputs) → welp daemon → grim screenshots
#
# Assertions are pixel-based (sampled output colours), log-based
# (WELP_FRAME_LOG paint counts/timings, /proc CPU ticks) and status-based
# (the IPC `animated=` field). Timing-sensitive checks assert *sets* of
# observed colours over a sampling window rather than exact sequences, so
# scheduler jitter does not flake the run.
#
# Usage:  tests/e2e-headless.sh            (BUILD=0 to reuse an existing binary)
# Env:    WELP_BIN=path  KEEP_WORK=1 (keep temp dir on exit)
# Missing sway/ffmpeg/grim/python3-PIL → SKIP (exit 0). Any failed check → exit 1.

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WELP_BIN="${WELP_BIN:-$ROOT/target/debug/welp}"
PASS=0; FAIL=0; SKIPS=()
note() { echo "== $*"; }
ok()   { PASS=$((PASS+1)); echo "ok   - $*"; }
bad()  { FAIL=$((FAIL+1)); echo "FAIL - $*"; }
skip() { SKIPS+=("$*"); echo "skip - $*"; }
check() { # check <description> <condition...>
  local desc="$1"; shift
  if "$@" >/dev/null 2>&1; then ok "$desc"; else bad "$desc"; fi
}

for tool in sway swaymsg ffmpeg ffprobe grim python3; do
  command -v "$tool" >/dev/null || { echo "SKIP: $tool not found"; exit 0; }
done
python3 -c 'import PIL' 2>/dev/null || { echo "SKIP: python3 PIL not found"; exit 0; }

WORK="$(mktemp -d /tmp/welp-e2e.XXXXXX)"
export XDG_RUNTIME_DIR="$WORK/xdg"
mkdir -p "$XDG_RUNTIME_DIR/empty-bin"
chmod 700 "$XDG_RUNTIME_DIR"
export WAYLAND_DISPLAY="wayland-1"
# Never leak the host session into detection: welp must see *this* sway.
unset HYPRLAND_INSTANCE_SIGNATURE NIRI_SOCKET
export XDG_CURRENT_DESKTOP="sway"

SWAY_PID=""; DAEMON_PID=""
cleanup() {
  if [ -n "$DAEMON_PID" ]; then
    "$WELP_BIN" stop >/dev/null 2>&1
    sleep 0.3
    kill "$DAEMON_PID" 2>/dev/null
  fi
  [ -n "$SWAY_PID" ] && kill "$SWAY_PID" 2>/dev/null
  if [ "${KEEP_WORK:-0}" = "1" ]; then
    echo "work dir kept: $WORK"
  else
    rm -rf "$WORK"
  fi
}
trap cleanup EXIT

# --- build ---------------------------------------------------------------
if [ "${BUILD:-1}" = "1" ]; then
  note "building welp (default features, falling back to --no-default-features)"
  if ! (cd "$ROOT" && cargo build 2>"$WORK/build.log"); then
    echo "default build failed, retrying without vulkan (see $WORK/build.log)"
    (cd "$ROOT" && cargo build --no-default-features 2>>"$WORK/build.log") \
      || { echo "BUILD FAILED"; sed -n '1,40p' "$WORK/build.log"; exit 1; }
  fi
fi
[ -x "$WELP_BIN" ] || { echo "no welp binary at $WELP_BIN"; exit 1; }

# --- fixtures --------------------------------------------------------------
note "generating fixtures in $WORK"
ffmpeg -y -v error -f lavfi -i color=c=red:s=320x180:d=1 -frames:v 1 "$WORK/red.png"
# GIF: blue 0.7s + lime 0.7s (1.4s loop — deliberately not a round second,
# so periodic sampling cannot alias onto one phase).
ffmpeg -y -v error \
  -f lavfi -i "color=c=blue:s=320x180:d=0.7:r=10,format=rgb8" \
  -f lavfi -i "color=c=lime:s=320x180:d=0.7:r=10,format=rgb8" \
  -filter_complex "[0][1]concat=n=2:v=1:a=0,format=rgb8" "$WORK/anim.gif"
# Asymmetric GIF: frame 0 (held 3s) is top-red / bottom-blue, frame 1 the
# inverse. Catches vertical-flip regressions in live-frame upload that
# solid-colour fixtures cannot see (the GL flip moved into the shader).
ffmpeg -y -v error \
  -f lavfi -i "color=c=red:s=640x180:d=3:r=10,format=rgb8" \
  -f lavfi -i "color=c=blue:s=640x180:d=3:r=10,format=rgb8" \
  -f lavfi -i "color=c=blue:s=640x180:d=3:r=10,format=rgb8" \
  -f lavfi -i "color=c=red:s=640x180:d=3:r=10,format=rgb8" \
  -filter_complex "[0:v][1:v]vstack=inputs=2[a];[2:v][3:v]vstack=inputs=2[b];[a][b]concat=n=2:v=1:a=0,format=rgb8" "$WORK/asym.gif"
# Moving-pattern MP4 (every frame differs): for loop-gap checks, where
# solid-colour fixtures legitimately skip duplicate paints.
ffmpeg -y -v error -f lavfi -i "testsrc2=size=320x180:rate=10:d=2" \
  -c:v libx264 -pix_fmt yuv420p "$WORK/moving.mp4" 2>/dev/null \
  || ffmpeg -y -v error -f lavfi -i "testsrc2=size=320x180:rate=10:d=2" \
  -c:v mpeg4 -pix_fmt yuv420p "$WORK/moving.mp4"
# MP4: blue 0.6s + lime 0.6s (1.2s loop), x264 with mpeg4 fallback.
ffmpeg -y -v error \
  -f lavfi -i "color=c=blue:s=320x180:d=0.6:r=10" \
  -f lavfi -i "color=c=lime:s=320x180:d=0.6:r=10" \
  -filter_complex "[0][1]concat=n=2:v=1:a=0,format=yuv420p" \
  -c:v libx264 -pix_fmt yuv420p "$WORK/anim.mp4" 2>/dev/null \
|| ffmpeg -y -v error \
  -f lavfi -i "color=c=blue:s=320x180:d=0.6:r=10" \
  -f lavfi -i "color=c=lime:s=320x180:d=0.6:r=10" \
  -filter_complex "[0][1]concat=n=2:v=1:a=0,format=yuv420p" \
  -c:v mpeg4 -pix_fmt yuv420p "$WORK/anim.mp4"

# --- sway (headless) ---------------------------------------------------------
cat >"$WORK/sway.conf" <<'EOF'
output HEADLESS-1 resolution 1280x720 position 0,0
output HEADLESS-2 resolution 1280x720 position 1280,0
EOF
note "starting headless sway"
WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=2 sway -c "$WORK/sway.conf" >"$WORK/sway.log" 2>&1 &
SWAY_PID=$!
for _ in $(seq 1 100); do
  [ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] && [ -S "$XDG_RUNTIME_DIR"/sway-ipc.*.sock ] && break
  kill -0 "$SWAY_PID" 2>/dev/null || { echo "sway died:"; cat "$WORK/sway.log"; exit 1; }
  sleep 0.1
done
export SWAYSOCK="$(echo "$XDG_RUNTIME_DIR"/sway-ipc.*.sock)"
swaymsg -t get_outputs >/dev/null 2>&1 || { echo "swaymsg cannot talk to harness sway"; exit 1; }
note "sway up (SWAYSOCK=$SWAYSOCK)"

# --- helpers -----------------------------------------------------------------
status() { "$WELP_BIN" status 2>&1; }
centre() { # centre <png> [x] [y] → "r,g,b"
  python3 - "$1" "${2:-640}" "${3:-360}" <<'PY'
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB")
print(",".join(str(c) for c in im.getpixel((int(sys.argv[2]), int(sys.argv[3])))))
PY
}
classify() { # "<r,g,b>" → red|blue|lime|other
  python3 -c "
import sys
r,g,b = map(int, sys.argv[1].split(','))
cands = {'red':(255,0,0),'blue':(0,0,255),'lime':(0,255,0)}
best = min(cands, key=lambda k: sum((a-c)**2 for a,c in zip((r,g,b), cands[k])))
d = sum((a-c)**2 for a,c in zip((r,g,b), cands[best]))
print(best if d < 120*120 else 'other')
" "$1"
}
close_to() { # close_to "r,g,b" "r,g,b" → exit 0 if within 28 LSB euclidean/channel
  python3 -c "
import sys
a = tuple(map(int, sys.argv[1].split(',')))
b = tuple(map(int, sys.argv[2].split(',')))
sys.exit(0 if sum((x-y)**2 for x, y in zip(a, b)) <= 3 * 28 * 28 else 1)
" "$1" "$2"
}
sample_colours() { # sample_colours <n> <interval_s> [x] [y] → unique classified colours, space-separated
  local n="$1" iv="$2" x="${3:-640}" y="${4:-360}" f
  local out=""
  for i in $(seq 1 "$n"); do
    f="$WORK/sample.png"
    grim "$f" >/dev/null 2>&1 || { echo "grim failed"; return 1; }
    out="$out $(classify "$(centre "$f" "$x" "$y")")"
    [ "$i" -lt "$n" ] && sleep "$iv"
  done
  echo "$out" | tr ' ' '\n' | sort -u | tr '\n' ' '
}
framelines() { wc -l < "$1" 2>/dev/null || echo 0; }
max_gap_after() { # max_gap_after <logfile> <skip_lines> → max inter-paint gap ms (skips first 3 paints)
  python3 - "$1" "$2" <<'PYEOF'
import sys
lines = [l.split() for l in open(sys.argv[1]) if len(l.split()) >= 2]
ts = [int(r[1]) for r in lines[int(sys.argv[2]) + 3:]]
gaps = [(b - a) / 1e6 for a, b in zip(ts, ts[1:])]
print(int(max(gaps)) if gaps else 0)
PYEOF
}
paint_us_median() { # paint_us_median <frame_log> → median µs in col 4, or "?"
  awk 'NF>=4 {print $4}' "$1" 2>/dev/null | sort -n | awk 'NF{a[NR]=$1}END{if(NR)print a[int(NR/2)]; else print "?"}'
}
cpu_ticks() { awk '{print $14+$15}' "/proc/$1/stat" 2>/dev/null || echo 0; }

start_daemon() { # start_daemon <backend> <frame_log> [extra env assignments...]
  local backend="$1" log="$2"; shift 2
  env XDG_CONFIG_HOME="$WORK/xdg-config" "$@" WELP_FRAME_LOG="$log" "$WELP_BIN" daemon --backend "$backend" \
      --wallpaper "$WORK/red.png" >"$WORK/welp-$backend.log" 2>&1 &
  DAEMON_PID=$!
  for _ in $(seq 1 100); do
    "$WELP_BIN" ping >/dev/null 2>&1 && return 0
    kill -0 "$DAEMON_PID" 2>/dev/null || { echo "daemon died:"; cat "$WORK/welp-$backend.log"; return 1; }
    sleep 0.1
  done
  echo "daemon did not answer ping"; return 1
}
stop_daemon() {
  "$WELP_BIN" stop >/dev/null 2>&1
  for _ in $(seq 1 50); do kill -0 "$DAEMON_PID" 2>/dev/null || break; sleep 0.1; done
  kill "$DAEMON_PID" 2>/dev/null; DAEMON_PID=""
}

# === CPU backend: still → GIF → MP4 (loop) → still → per-output GIF =========
note "scenario: cpu backend"
start_daemon cpu "$WORK/cpu-frames.log" || exit 1
sleep 0.5
st="$(status)"
echo "$st" | grep -q "backend=cpu" && ok "status shows cpu backend" || bad "status shows cpu backend ($st)"
echo "$st" | grep -q "animated=no" && ok "still wallpaper: animated=no" || bad "still wallpaper: animated=no ($st)"
[ "$(classify "$(centre "$WORK/shot.png" 2>/dev/null || { grim "$WORK/shot.png"; centre "$WORK/shot.png"; })")" = "red" ] \
  && ok "still wallpaper renders red" || bad "still wallpaper renders red"
echo "$st" | grep -q "layout=sway" && ok "layout detected from harness sway" || bad "layout detected from harness sway ($st)"

t0=$(cpu_ticks "$DAEMON_PID"); n0=$(framelines "$WORK/cpu-frames.log")
sleep 1.0
t1=$(cpu_ticks "$DAEMON_PID"); n1=$(framelines "$WORK/cpu-frames.log")
[ $((t1-t0)) -le 2 ] && ok "static idle costs ~0 CPU ticks ($((t1-t0)) in 1s)" || bad "static idle CPU ticks ($((t1-t0)))"
[ "$((n1-n0))" = "0" ] && ok "static idle paints nothing" || bad "static idle painted $((n1-n0)) frames"

"$WELP_BIN" set "$WORK/anim.gif" --transition fade --duration 300 >/dev/null
sleep 0.4
echo "$(status)" | grep -q "animated=anim.gif" && ok "gif: status animated=anim.gif" || bad "gif: status animated=anim.gif ($(status))"
n0=$(framelines "$WORK/cpu-frames.log")
cols="$(sample_colours 8 0.35)"
echo "gif samples: $cols"
echo "$cols" | grep -qw blue && echo "$cols" | grep -qw lime \
  && ok "gif animates under compositor (blue+lime seen)" || bad "gif colours seen: $cols"
n1=$(framelines "$WORK/cpu-frames.log")
[ $((n1-n0)) -ge 4 ] && ok "gif paints advancing frames ($((n1-n0)) over sampling window)" || bad "gif frame count delta $((n1-n0))"
note "cpu gif paint_us median: $(paint_us_median "$WORK/cpu-frames.log") µs"

mp4_off=$(framelines "$WORK/cpu-frames.log")
"$WELP_BIN" set "$WORK/anim.mp4" --transition fade --duration 200 >/dev/null
sleep 0.4
echo "$(status)" | grep -q "animated=anim.mp4" && ok "mp4: status animated=anim.mp4" || bad "mp4: status animated=anim.mp4 ($(status))"
cols="$(sample_colours 10 0.3)"
echo "mp4 samples: $cols"
echo "$cols" | grep -qw blue && echo "$cols" | grep -qw lime \
  && ok "mp4 animates and loops (blue+lime over >2 loops)" || bad "mp4 colours seen: $cols"
note "cpu mp4 paint_us median: $(paint_us_median "$WORK/cpu-frames.log") µs"
gap=$(max_gap_after "$WORK/cpu-frames.log" "$mp4_off")
[ "$gap" -lt 300 ] && ok "mp4 loop crossings have no freeze (max gap ${gap}ms)" || bad "mp4 loop freeze gap ${gap}ms"
mdelta=$(( $(framelines "$WORK/cpu-frames.log") - mp4_off ))
[ "$mdelta" -ge 40 ] && ok "mp4 paints at source rate by default ($mdelta frames since set)" || bad "mp4 paint rate collapsed ($mdelta frames since set)"

# Pre-rendered .wvid: render the mp4 fixture offline, then play it back
# with no ffmpeg process at all (tile decompress + upload only).
if "$WELP_BIN" render "$WORK/anim.mp4" -o "$WORK/anim.wvid" >/dev/null 2>&1; then
  wvid_off=$(framelines "$WORK/cpu-frames.log")
  "$WELP_BIN" set "$WORK/anim.wvid" --transition fade --duration 200 >/dev/null
  sleep 0.4
  echo "$(status)" | grep -q "animated=anim.wvid" && ok "wvid: status animated=anim.wvid" || bad "wvid: status animated=anim.wvid ($(status))"
  cols="$(sample_colours 8 0.3)"
  echo "wvid samples: $cols"
  echo "$cols" | grep -qw blue && echo "$cols" | grep -qw lime \
    && ok "wvid animates (blue+lime seen)" || bad "wvid colours seen: $cols"
  # Loop-gap check on a moving-pattern wvid (every frame changes, 2s loop):
  if "$WELP_BIN" render "$WORK/moving.mp4" -o "$WORK/moving.wvid" >/dev/null 2>&1; then
    mv_off=$(framelines "$WORK/cpu-frames.log")
    "$WELP_BIN" set "$WORK/moving.wvid" --transition fade --duration 1 >/dev/null
    sleep 3.2
    gap=$(max_gap_after "$WORK/cpu-frames.log" "$mv_off")
    [ "$gap" -lt 300 ] && ok "wvid loop crossings have no freeze (max gap ${gap}ms)" || bad "wvid loop freeze gap ${gap}ms"
  else
    bad "welp render moving.mp4 -> moving.wvid failed"
  fi
  if pgrep -P "$DAEMON_PID" ffmpeg >/dev/null 2>&1; then
    bad "wvid playback spawned an ffmpeg child"
  else
    ok "wvid playback has no ffmpeg child"
  fi
else
  bad "welp render anim.mp4 -> anim.wvid failed"
fi

# Back to still: animation source (and its ffmpeg child) must be gone.
"$WELP_BIN" set "$WORK/red.png" --transition wipe --duration 300 >/dev/null
sleep 0.8
echo "$(status)" | grep -q "animated=no" && ok "back to still: animated=no" || bad "back to still: animated=no ($(status))"
if pgrep -P "$DAEMON_PID" >/dev/null 2>&1; then
  bad "ffmpeg child still running after leaving mp4"
else
  ok "ffmpeg child reaped after leaving mp4"
fi
n0=$(framelines "$WORK/cpu-frames.log"); sleep 0.7; n1=$(framelines "$WORK/cpu-frames.log")
[ "$((n1-n0))" = "0" ] && ok "still again: no further paints" || bad "still again painted $((n1-n0))"

# Per-output animation: HEADLESS-1 animates, HEADLESS-2 stays red.
"$WELP_BIN" set "$WORK/anim.gif" --output HEADLESS-1 --transition fade --duration 200 >/dev/null
sleep 0.4
cols1="$(sample_colours 6 0.35 640 360)"
cols2="$(sample_colours 2 0.2 1920 360)"
echo "per-output: left=$cols1 right=$cols2"
{ echo "$cols1" | grep -qw blue && echo "$cols1" | grep -qw lime; } \
  && ok "per-output gif animates on HEADLESS-1" || bad "per-output left colours: $cols1"
{ echo "$cols2" | grep -qw red && ! echo "$cols2" | grep -qw blue && ! echo "$cols2" | grep -qw lime; } \
  && ok "per-output: HEADLESS-2 stays red" || bad "per-output right colours: $cols2"
stop_daemon

# === GL backend (best-effort: headless EGL may be unavailable) ==============
note "scenario: gl backend"
if start_daemon gl "$WORK/gl-frames.log"; then
  sleep 0.5
  if status | grep -q "backend=gl"; then
    "$WELP_BIN" set "$WORK/anim.gif" --transition fade --duration 300 >/dev/null
    sleep 0.4
    cols="$(sample_colours 8 0.35)"
    echo "gl gif samples: $cols"
    echo "$cols" | grep -qw blue && echo "$cols" | grep -qw lime \
      && ok "gl gif animates (blue+lime seen)" || bad "gl gif colours seen: $cols"
    note "gl gif paint_us median: $(paint_us_median "$WORK/gl-frames.log") µs"
    # Live-frame orientation: asym.gif frame 0 is top-red/bottom-blue for 3s.
    # With a 1ms transition we land on it immediately; a flip bug swaps the
    # halves and fails this deterministically (solid fixtures cannot).
    "$WELP_BIN" set "$WORK/asym.gif" --transition fade --duration 1 >/dev/null
    sleep 0.6
    grim "$WORK/asym.png" >/dev/null 2>&1
    top="$(classify "$(centre "$WORK/asym.png" 640 180)")"
    bot="$(classify "$(centre "$WORK/asym.png" 640 540)")"
    if [ "$top" = "red" ] && [ "$bot" = "blue" ]; then
      ok "gl live frames are not vertically flipped (top=$top bottom=$bot)"
    else
      bad "gl live frame orientation wrong (top=$top bottom=$bot, want red/blue)"
    fi
    # NV12 transport accuracy on GL: pure blue/lime segments must land
    # within 28 LSB of the primaries (catches matrix/range mistakes that
    # the loose classify() above cannot).
    "$WELP_BIN" set "$WORK/anim.mp4" --transition fade --duration 1 >/dev/null
    sleep 0.4
    saw_blue=0; saw_lime=0
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      grim "$WORK/nv12.png" >/dev/null 2>&1
      rgb="$(centre "$WORK/nv12.png")"
      close_to "$rgb" "0,0,255" && saw_blue=1
      close_to "$rgb" "0,255,0" && saw_lime=1
      sleep 0.3
    done
    if [ "$saw_blue" = 1 ] && [ "$saw_lime" = 1 ]; then
      ok "gl mp4 NV12 colours accurate (blue+lime within 28 LSB)"
    else
      bad "gl mp4 NV12 colours off (blue=$saw_blue lime=$saw_lime)"
    fi
    # Outgoing animation keeps playing under a long wipe mask: during a 3s
    # wipe to red, the not-yet-revealed right side must keep changing
    # (gif segments), and finish red.
    "$WELP_BIN" set "$WORK/anim.gif" --transition fade --duration 200 >/dev/null
    sleep 0.8
    wipe_off=$(framelines "$WORK/gl-frames.log")
    "$WELP_BIN" set "$WORK/red.png" --transition wipe --duration 3000 >/dev/null
    rsamples=""
    for _ in 1 2 3 4 5; do
      grim "$WORK/wipe.png" >/dev/null 2>&1
      rsamples="$rsamples $(centre "$WORK/wipe.png" 1130 360)"
      sleep 0.55
    done
    last_rgb=$(echo "$rsamples" | awk '{print $NF}')
    wdelta=$(( $(framelines "$WORK/gl-frames.log") - wipe_off ))
    # Floor is ~50fps: enough to catch a genuine collapse (single-digit fps)
    # with margin for slow software rendering (CI llvmpipe paints at ~7ms,
    # which caps this window near 180 frames where a fast host exceeds 240).
    [ "$wdelta" -ge 140 ] && ok "transition paints at display rate by default ($wdelta frames in ~2.8s)" || bad "transition paint rate collapsed ($wdelta frames)"
    if python3 -c "
import sys
vals=[tuple(map(int,v.split(','))) for v in sys.argv[1:]]
best=max((sum((a-c)**2 for a,c in zip(x,y))**0.5 for i,x in enumerate(vals) for y in vals[i+1:]), default=0)
sys.exit(0 if best>40 else 1)" $rsamples \
       && [ "$(classify "$last_rgb")" = "red" ]; then
      ok "outgoing gif keeps playing under wipe mask (samples:$rsamples)"
    else
      bad "outgoing gif froze during wipe (samples:$rsamples last=$last_rgb)"
    fi
    # Directional wipe: the reveal edge travels along --direction. Mid-way
    # through a downward wipe to blue, the top is new and the bottom is old.
    "$WELP_BIN" set "$WORK/red.png" --transition fade --duration 200 >/dev/null
    sleep 0.8
    ffmpeg -y -v error -f lavfi -i color=c=blue:s=320x180:d=1 "$WORK/blue.png"
    "$WELP_BIN" set "$WORK/blue.png" --transition wipe --direction down --duration 3000 >/dev/null
    sleep 1.5
    grim "$WORK/dirwipe.png" >/dev/null 2>&1
    dtop="$(classify "$(centre "$WORK/dirwipe.png" 640 60)")"
    dbot="$(classify "$(centre "$WORK/dirwipe.png" 640 660)")"
    if [ "$dtop" = "blue" ] && [ "$dbot" = "red" ]; then
      ok "wipe --direction down reveals top-first (top=$dtop bottom=$dbot)"
    else
      bad "wipe --direction down wrong (top=$dtop bottom=$dbot)"
    fi
    # A user shader gets the same direction through u_direction/ww_along.
    sleep 2.0
    mkdir -p "$WORK/xdg-config/welp/shaders"
    cat > "$WORK/xdg-config/welp/shaders/diagwipe.frag" <<'EOF'
void main() {
    float feather = 120.0;
    float span = ww_dir_span();
    float m = clamp(
        (u_progress * (span + feather) - ww_along(v_uv) * span) / feather,
        0.0, 1.0);
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
EOF
    "$WELP_BIN" set "$WORK/red.png" --transition diagwipe --direction up --duration 3000 >/dev/null
    sleep 1.5
    grim "$WORK/dircustom.png" >/dev/null 2>&1
    dtop="$(classify "$(centre "$WORK/dircustom.png" 640 60)")"
    dbot="$(classify "$(centre "$WORK/dircustom.png" 640 660)")"
    if [ "$dtop" = "blue" ] && [ "$dbot" = "red" ]; then
      ok "custom shader follows --direction up via ww_along (top=$dtop bottom=$dbot)"
    else
      bad "custom shader direction wrong (top=$dtop bottom=$dbot)"
    fi
    # Diagonal slide snaps to its dominant axis (45deg -> horizontal here):
    # mid-transition the seam is a clean vertical line, old left / new right,
    # with no stretched corner wedges.
    sleep 2.0
    "$WELP_BIN" set "$WORK/blue.png" --transition slide --direction 45deg --duration 3000 >/dev/null
    sleep 1.5
    grim "$WORK/slidediag.png" >/dev/null 2>&1
    dleft="$(classify "$(centre "$WORK/slidediag.png" 300 360)")"
    dright="$(classify "$(centre "$WORK/slidediag.png" 2000 360)")"
    if [ "$dleft" = "red" ] && [ "$dright" = "blue" ]; then
      ok "slide --direction 45deg snaps to dominant axis, seam synced (left=$dleft right=$dright)"
    else
      bad "slide --direction 45deg wrong (left=$dleft right=$dright)"
    fi
  else
    skip "gl backend unavailable in this host's headless EGL ($(status | cut -d' ' -f1))"
  fi
  stop_daemon
else
  skip "gl daemon failed to start in headless EGL"
  DAEMON_PID=""
fi

# === Vulkan backend (best-effort, needs the vulkan feature + a device) =====
note "scenario: vulkan backend"
if start_daemon vulkan "$WORK/vk-frames.log"; then
  sleep 0.5
  if status | grep -q "backend=vulkan"; then
    "$WELP_BIN" set "$WORK/anim.gif" --transition fade --duration 300 >/dev/null
    sleep 0.4
    cols="$(sample_colours 8 0.35)"
    echo "vk gif samples: $cols"
    echo "$cols" | grep -qw blue && echo "$cols" | grep -qw lime \
      && ok "vulkan gif animates (blue+lime seen)" || bad "vulkan gif colours seen: $cols"
    note "vk gif paint_us median: $(paint_us_median "$WORK/vk-frames.log") µs"
    "$WELP_BIN" set "$WORK/anim.mp4" --transition fade --duration 1 >/dev/null
    sleep 0.4
    saw_blue=0; saw_lime=0
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      grim "$WORK/nv12vk.png" >/dev/null 2>&1
      rgb="$(centre "$WORK/nv12vk.png")"
      close_to "$rgb" "0,0,255" && saw_blue=1
      close_to "$rgb" "0,255,0" && saw_lime=1
      sleep 0.3
    done
    if [ "$saw_blue" = 1 ] && [ "$saw_lime" = 1 ]; then
      ok "vk mp4 NV12 colours accurate (blue+lime within 28 LSB)"
    else
      bad "vk mp4 NV12 colours off (blue=$saw_blue lime=$saw_lime)"
    fi
  else
    skip "vulkan backend unavailable here ($(status | cut -d' ' -f1))"
  fi
  stop_daemon
else
  skip "vulkan daemon failed to start here"
  DAEMON_PID=""
fi

# === MP4 without ffmpeg in PATH must fail cleanly ==========================
# === config.yaml: per-monitor animation + transition fps caps ==============
note "scenario: config.yaml fps caps"
mkdir -p "$WORK/xdg-config/welp"
cat >"$WORK/xdg-config/welp/config.yaml" <<'EOF'
fps: 10
transition_fps: 10
outputs:
  HEADLESS-1:
    fps: 2
    transition_fps: 2
  HEADLESS-2:
    fps: 10
    transition_fps: 10
EOF
start_daemon cpu "$WORK/cfg-frames.log" || exit 1
sleep 0.5
st="$(status)"
echo "$st"
if python3 - "$st" <<'PYEOF'
import re, sys
st = sys.argv[1]
outs = re.search(r"outputs=(.*?) transition=", st).group(1).split(", ")
names = [o.split(" ")[0] for o in outs]
anim = re.search(r"anim_fps=([^ ]+)", st).group(1).split(",")
trans = re.search(r"transition_fps=([^ ]+)", st).group(1).split(",")
m = dict(zip(names, anim)); t = dict(zip(names, trans))
sys.exit(0 if m.get("HEADLESS-1") == "2" and m.get("HEADLESS-2") == "10"
         and t.get("HEADLESS-1") == "2" and t.get("HEADLESS-2") == "10" else 1)
PYEOF
then ok "status reports per-output anim/transition fps from config"
else bad "status fps fields wrong: $st"; fi
count_label() { awk -v L="$2" '$1==L{c++} END{print c+0}' "$1"; }
"$WELP_BIN" set "$WORK/anim.mp4" --transition fade --duration 1 >/dev/null
sleep 0.5
c1_0=$(count_label "$WORK/cfg-frames.log" HEADLESS-1)
c2_0=$(count_label "$WORK/cfg-frames.log" HEADLESS-2)
sleep 2
c1_1=$(count_label "$WORK/cfg-frames.log" HEADLESS-1)
c2_1=$(count_label "$WORK/cfg-frames.log" HEADLESS-2)
d1=$((c1_1-c1_0)); d2=$((c2_1-c2_0))
echo "anim paints/2s: HEADLESS-1(cap2)=$d1 HEADLESS-2(cap10)=$d2"
if [ "$d1" -le 9 ] && [ "$d2" -ge 14 ]; then
  ok "per-output animation fps caps hold (H1<=9 in 2s, H2>=14 in 2s)"
else
  bad "per-output animation fps caps violated (H1=$d1 H2=$d2)"
fi
# Transition cap: 3s wipe, count paints per output during it.
"$WELP_BIN" set "$WORK/red.png" --transition wipe --duration 3000 >/dev/null
sleep 0.2
t1_0=$(count_label "$WORK/cfg-frames.log" HEADLESS-1)
t2_0=$(count_label "$WORK/cfg-frames.log" HEADLESS-2)
sleep 3.2
t1_1=$(count_label "$WORK/cfg-frames.log" HEADLESS-1)
t2_1=$(count_label "$WORK/cfg-frames.log" HEADLESS-2)
td1=$((t1_1-t1_0)); td2=$((t2_1-t2_0))
echo "transition paints/3s: HEADLESS-1(cap2)=$td1 HEADLESS-2(cap10)=$td2"
if [ "$td1" -le 12 ] && [ "$td2" -ge 15 ]; then
  ok "per-output transition fps caps hold (H1<=12 in 3s, H2>=15 in 3s)"
else
  bad "per-output transition fps caps violated (H1=$td1 H2=$td2)"
fi
stop_daemon

# === config.yaml refresh tokens: per-output @refresh_rate exempt from global cap ===
note "scenario: config.yaml @refresh_rate tokens"
cat >"$WORK/xdg-config/welp/config.yaml" <<'EOF'
fps: 2
transition_fps: 2
outputs:
  HEADLESS-1:
    fps: "@refresh_rate"
    transition_fps: hz
  HEADLESS-2:
    fps: 3
    transition_fps: 3
EOF
start_daemon cpu "$WORK/token-frames.log" || exit 1
sleep 0.5
st="$(status)"
if python3 - "$st" <<'PYEOF'
import re, sys
st = sys.argv[1]
outs = re.search(r"outputs=(.*?) transition=", st).group(1).split(", ")
names = [o.split(" ")[0] for o in outs]
anim = re.search(r"anim_fps=([^ ]+)", st).group(1).split(",")
trans = re.search(r"transition_fps=([^ ]+)", st).group(1).split(",")
m = dict(zip(names, anim)); t = dict(zip(names, trans))
# Headless outputs report refresh 0, so @refresh_rate resolves to the 60 fallback.
sys.exit(0 if m.get("HEADLESS-1") == "60" and m.get("HEADLESS-2") == "3"
         and t.get("HEADLESS-1") == "60" and t.get("HEADLESS-2") == "3" else 1)
PYEOF
then ok "status resolves @refresh_rate tokens per output (H1=60 fallback, H2=3)"
else bad "status token resolution wrong: $st"; fi
"$WELP_BIN" set "$WORK/anim.mp4" --transition fade --duration 1 >/dev/null
sleep 0.5
k1_0=$(count_label "$WORK/token-frames.log" HEADLESS-1)
k2_0=$(count_label "$WORK/token-frames.log" HEADLESS-2)
sleep 2
k1_1=$(count_label "$WORK/token-frames.log" HEADLESS-1)
k2_1=$(count_label "$WORK/token-frames.log" HEADLESS-2)
kd1=$((k1_1-k1_0)); kd2=$((k2_1-k2_0))
echo "token anim paints/2s: HEADLESS-1(@refresh)=$kd1 HEADLESS-2(cap3)=$kd2"
if [ "$kd1" -ge 14 ] && [ "$kd2" -le 9 ]; then
  ok "refresh-token output runs at source rate despite global cap 2"
else
  bad "refresh-token exemption failed (H1=$kd1 H2=$kd2)"
fi
stop_daemon

note "scenario: mp4 with no ffmpeg on PATH"
start_daemon cpu "$WORK/noffmpeg-frames.log" "PATH=$WORK/empty-bin" || exit 1
out="$("$WELP_BIN" set "$WORK/anim.mp4" 2>&1)"
if echo "$out" | grep -qi ffmpeg && echo "$(status)" | grep -q "animated=no"; then
  ok "mp4 without ffmpeg: set fails with ffmpeg hint, wallpaper intact"
else
  bad "mp4 without ffmpeg: out=[$out] status=[$(status)]"
fi
stop_daemon

echo
echo "PASS=$PASS FAIL=$FAIL SKIPS=${#SKIPS[@]}"
[ "${#SKIPS[@]}" -gt 0 ] && printf 'skip - %s\n' "${SKIPS[@]}"
[ "$FAIL" = "0" ]
