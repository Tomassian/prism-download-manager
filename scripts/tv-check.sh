#!/bin/bash
# Runs the portable build with two made-up episodes through "For the TV" (TV workflows only).
#   tv-check.sh            the zip in packaging/out
#   tv-check.sh <release>  the zip of a release
set -euo pipefail
echo "commit ${GITHUB_SHA:-}"
export PATH="$PATH:/c/ProgramData/chocolatey/bin"
command -v ffmpeg > /dev/null || choco install ffmpeg -y --no-progress | tail -1
mkdir -p check/films check/shots check/zip
if [ -n "${1:-}" ]; then
  gh release download "$1" --pattern '*portable.zip' --dir check/zip
  (cd extension && npm ci --ignore-scripts > /dev/null)
else
  cp packaging/out/Prism-*-portable.zip check/zip/
fi
powershell -NoProfile -Command "Expand-Archive (Get-Item check/zip/*.zip) check/app"
printf '1\n00:00:00,500 --> 00:00:04,500\nПривет, телевизор\n' > check/s.srt
for n in 1 2; do
  ffmpeg -hide_banner -loglevel error -nostdin -y -f lavfi -i testsrc2=size=1920x800:rate=24:duration=5 \
    -f lavfi -i sine=frequency=300:duration=5 -f lavfi -i sine=frequency=600:duration=5 -i check/s.srt \
    -map 0:v -map 1:a -map 2:a -map 3:s -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a ac3 -ac 6 -c:s srt \
    -metadata:s:a:0 language=eng -metadata:s:a:1 language=rus -metadata:s:a:1 title="Дубляж" -metadata:s:s:0 language=rus \
    "check/films/Серия $n.mkv"
done
# WebView2 leaves the environment variable out when the app runs as an administrator.
for v in prism.exe '*'; do
  MSYS_NO_PATHCONV=1 reg add 'HKLM\SOFTWARE\Policies\Microsoft\Edge\WebView2\AdditionalBrowserArguments' /v "$v" /t REG_SZ /d '--remote-debugging-port=9333' /f > /dev/null
done
exe=$(cygpath -wa "$(find check/app -name prism.exe)")
echo "exe: $exe"
code=0
node scripts/tv-check.mjs "$exe" "$(cygpath -wa check/data)" "$(cygpath -wa check/shots)" \
  "$(cygpath -wa 'check/films/Серия 1.mkv')" "$(cygpath -wa 'check/films/Серия 2.mkv')" || code=$?
desktop=$(cygpath "$(powershell -NoProfile -Command "[Environment]::GetFolderPath('Desktop')")")
ls -l "$desktop/Для телевизора" || true
for f in "$desktop/Для телевизора"/*.mp4; do
  [ -f "$f" ] && ffprobe -v error -show_entries stream=codec_name,width,height,channels:stream_tags=language -of compact "$f"
done
if [ $code != 0 ]; then
  tail -n 40 check/data/logs/* 2>/dev/null || true
fi
exit $code
