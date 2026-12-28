set -euxo pipefail
P="$GITHUB_WORKSPACE/proof"; OUT="$GITHUB_WORKSPACE/shots"; mkdir -p "$OUT"
python3 "$P/seed.py" seed
"$GITHUB_WORKSPACE/engine/target/debug/ouro-v2" migrate-arc --bundle ~/AgentBundles/companion.ouro --export --json
python3 "$P/seed.py" summary
"$GITHUB_WORKSPACE/engine/target/debug/ouro-v2" up --bundle ~/AgentBundles/companion.ouro --synthetic --json
python3 "$P/seed.py" check
cd "$GITHUB_WORKSPACE/engine/apps/apple"
swift build
BIN="$(swift build --show-bin-path)"
APP="$RUNNER_TEMP/Ouro.app"; mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN/OuroCompanionApp" "$APP/Contents/MacOS/"
find "$BIN" -maxdepth 1 -name '*.bundle' -exec cp -R {} "$APP/Contents/Resources/" \;
cat > "$APP/Contents/Info.plist" <<'PL'
<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>OuroCompanionApp</string><key>CFBundleIdentifier</key><string>bot.ouro.companion.proof</string>
<key>CFBundleName</key><string>Ouro</string><key>CFBundlePackageType</key><string>APPL</string><key>NSHighResolutionCapable</key><true/>
</dict></plist>
PL
open "$APP"; sleep 25
screencapture -x "$OUT/mac-0-launch.png"
swiftc -O "$P/press.swift" -o "$RUNNER_TEMP/press"
PID="$(pgrep -x OuroCompanionApp)"
"$RUNNER_TEMP/press" "$PID" key 5; sleep 3
"$RUNNER_TEMP/press" "$PID" press "Cares & episodes"; sleep 3
screencapture -x "$OUT/mac-1-page.png"; "$RUNNER_TEMP/press" "$PID" dump | tee "$OUT/mac-1-page.txt"
grep -q "harbour" "$OUT/mac-1-page.txt"
! grep -q "own_beat_every\|OLD CARE" "$OUT/mac-1-page.txt"
for s in empty unreadable; do
  python3 "$P/seed.py" $s; python3 "$P/seed.py" check
  "$RUNNER_TEMP/press" "$PID" key r; sleep 4
  screencapture -x "$OUT/mac-2-$s.png"; "$RUNNER_TEMP/press" "$PID" dump | tee "$OUT/mac-2-$s.txt"
done
grep -q "written anything here yet" "$OUT/mac-2-empty.txt"
grep -q "read this page" "$OUT/mac-2-unreadable.txt"
