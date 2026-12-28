#!/usr/bin/env bash
# Сборка приложения для macOS: универсальный .app (Apple Silicon + Intel) с нативным GUI
# (SwiftUI-оболочка + Rust-ядро telemost-bot) и установочный образ DMG.
#
# Нужны: macOS с Xcode Command Line Tools (swiftc, lipo, codesign, hdiutil, sips, iconutil),
# Rust (rustup) с целями aarch64-apple-darwin и x86_64-apple-darwin, Python 3, git.
# Результат: dist/telemost-bot-<версия>-macos-universal.dmg (внутри — «Телемост-бот.app»)
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

PY_BIN="$(command -v python3 || command -v python || true)"
VERSION="$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)"
APP_NAME="Телемост-бот"
# Сборку и подпись делаем во временном каталоге вне «Документов»: Finder/FileProvider в синхронизируемых
# папках навешивает расширенные атрибуты (com.apple.FinderInfo и т.п.), из-за которых codesign ругается.
WORK="$(mktemp -d "${TMPDIR:-/tmp}/telemost-bot-app.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
APP="$WORK/${APP_NAME}.app"
DMG="dist/telemost-bot-${VERSION}-macos-universal.dmg"
BUILD="$WORK/build"
mkdir -p "$WORK" dist

echo "== 1/6. Подготовка ассетов (модели TinyASR, исходники tinyasr)"
if [ ! -f vendor/tinyasr/src/lib.rs ] || [ ! -f models/en-ru-uk.tzf ]; then
  "$PY_BIN" scripts/fetch_assets.py
fi

echo "== 2/6. Rust-ядро (universal: arm64 + x86_64)"
rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null 2>&1 || true
cargo build --release --target aarch64-apple-darwin
cargo build --release --target x86_64-apple-darwin
mkdir -p "$BUILD"
lipo -create -output "$BUILD/telemost-bot" \
  target/aarch64-apple-darwin/release/telemost-bot \
  target/x86_64-apple-darwin/release/telemost-bot

echo "== 3/6. GUI-оболочка (SwiftUI, universal, macOS 12+)"
if [ ! -f macos/AppIcon.icns ]; then
  "$PY_BIN" scripts/make_icon.py
fi
swiftc -O -swift-version 5 -parse-as-library -target arm64-apple-macos12.0 \
  -framework SwiftUI -framework AppKit macos/TelemostBotApp.swift -o "$BUILD/TelemostBot-arm64"
swiftc -O -swift-version 5 -parse-as-library -target x86_64-apple-macos12.0 \
  -framework SwiftUI -framework AppKit macos/TelemostBotApp.swift -o "$BUILD/TelemostBot-x86_64"
lipo -create -output "$BUILD/TelemostBot" "$BUILD/TelemostBot-arm64" "$BUILD/TelemostBot-x86_64"

echo "== 4/6. Сборка ${APP_NAME}.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BUILD/TelemostBot" "$APP/Contents/MacOS/TelemostBot"
cp "$BUILD/telemost-bot" "$APP/Contents/MacOS/telemost-bot"
cp macos/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
sed "s/__VERSION__/${VERSION}/g" macos/Info.plist > "$APP/Contents/Info.plist"
printf 'APPL????' > "$APP/Contents/PkgInfo"

echo "== 5/6. Подпись (ad-hoc) и проверка"
xattr -cr "$APP"
codesign --force --sign - "$APP/Contents/MacOS/telemost-bot"
codesign --force --sign - "$APP/Contents/MacOS/TelemostBot"
codesign --force --sign - "$APP"
codesign --verify --deep --strict "$APP"
echo "    подпись ad-hoc: ok"

echo "== 6/6. Установочный образ DMG"
STAGE="$WORK/dmg-stage"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
cp scripts/macos-readme.txt "$STAGE/Читать перед запуском.txt"
cp LICENSE "$STAGE/LICENSE.txt"
rm -f "$DMG"
hdiutil create -volname "$APP_NAME" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
# Готовый .app лежит внутри DMG; отдельную копию в dist/ не кладём — в синхронизируемых папках
# (Документы/iCloud) Finder навешивает на неё атрибуты, ломающие проверку подписи.
rm -rf "dist/${APP_NAME}.app"

echo
echo "Готово:"
ls -lh "$DMG"
echo "Архитектуры: $(lipo -archs "$APP/Contents/MacOS/TelemostBot" 2>/dev/null) (GUI), $(lipo -archs "$APP/Contents/MacOS/telemost-bot" 2>/dev/null) (ядро)"
