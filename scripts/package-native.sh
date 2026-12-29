#!/usr/bin/env bash
# Packs native/target/release into dist-release/. Run from the repository root
# after `cargo build --release`, with one of: windows-x64, linux-x64, macos-x64, macos-arm64.
# File names carry no version, so the website can link to the latest release of each.
set -euo pipefail

platform="$1"
version="$(sed -n 's/^version = "\(.*\)"\r\{0,1\}$/\1/p' native/Cargo.toml | head -n 1)"
name="OpenVysor-$platform"
out="$PWD/dist-release"
stage="$out/$name"
built="$PWD/native/target/release/openvysor-native"

mkdir -p "$stage"
cp LICENSE "$stage/LICENSE.txt"
cp NOTICE "$stage/NOTICE.txt"
cp native/resources/scrcpy-LICENSE.txt "$stage/"

desktop_entry() {
  cat <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=OpenVysor
Comment=Mirror and control Android phones
Exec=openvysor
Icon=openvysor
Terminal=false
Categories=Utility;
StartupWMClass=openvysor
DESKTOP
}

build_deb() {
  local root="$out/deb"
  mkdir -p "$root/DEBIAN" "$root/usr/bin" "$root/usr/share/applications" \
    "$root/usr/share/icons/hicolor/32x32/apps" "$root/usr/share/doc/openvysor"
  install -m 755 "$built" "$root/usr/bin/openvysor"
  desktop_entry > "$root/usr/share/applications/openvysor.desktop"
  install -m 644 native/resources/icon.png "$root/usr/share/icons/hicolor/32x32/apps/openvysor.png"
  install -m 644 LICENSE NOTICE native/resources/scrcpy-LICENSE.txt native/resources/openh264-LICENSE.txt "$root/usr/share/doc/openvysor/"
  cat > "$root/DEBIAN/control" <<CONTROL
Package: openvysor
Version: $version
Section: utils
Priority: optional
Architecture: amd64
Depends: libc6 (>= 2.35), libasound2 | libasound2t64, libgl1
Recommends: adb, android-sdk-platform-tools-common
Maintainer: SahinurDEV <68515168+SahinurDEV@users.noreply.github.com>
Homepage: https://sahinurdev.github.io/OpenVysor/
Description: Mirror and control Android phones
 Free, open-source Android screen mirroring and control, with every
 phone app in its own window.
CONTROL
  dpkg-deb --root-owner-group --build "$root" "$out/$name.deb"
  rm -rf "$root"
}

build_dmg() {
  local folder="$out/dmg"
  mkdir -p "$folder"
  cp -R "$stage/OpenVysor.app" "$folder/"
  ln -s /Applications "$folder/Applications"
  cp "$stage"/*.txt "$folder/"
  # hdiutil sometimes reports a busy resource on a fresh runner.
  hdiutil create -volname OpenVysor -srcfolder "$folder" -ov -format UDZO "$out/$name.dmg" \
    || { sleep 5; hdiutil create -volname OpenVysor -srcfolder "$folder" -ov -format UDZO "$out/$name.dmg"; }
  rm -rf "$folder"
}

# The setup program with Start menu shortcuts and an uninstaller. MAKENSIS can point
# at makensis.exe when it is not on the PATH.
build_installer() {
  local makensis="${MAKENSIS:-}"
  if [ -z "$makensis" ]; then
    makensis="$(command -v makensis || true)"
  fi
  if [ -z "$makensis" ] && [ -x "/c/Program Files (x86)/NSIS/makensis.exe" ]; then
    makensis="/c/Program Files (x86)/NSIS/makensis.exe"
  fi
  if [ -z "$makensis" ]; then
    echo "makensis not found; install NSIS or set MAKENSIS" >&2
    exit 1
  fi
  # makensis is a Windows program, so it gets Windows paths.
  local source="$built.exe" target="$out/$name-setup.exe" script="packaging/windows/installer.nsi"
  if command -v cygpath >/dev/null; then
    source="$(cygpath -w "$source")"
    target="$(cygpath -w "$target")"
    script="$(cygpath -w "$script")"
  fi
  "$makensis" -V2 "-DVERSION=$version" "-DSOURCE=$source" "-DOUTFILE=$target" "$script"
}

case "$platform" in
  windows-*)
    cp "$built.exe" "$stage/OpenVysor.exe"
    cp "$built.exe" "$out/$name.exe"
    (cd "$out" && 7z a -tzip "$name.zip" "$name" >/dev/null)
    build_installer
    ;;
  linux-*)
    cp native/resources/openh264-LICENSE.txt "$stage/"
    cp "$built" "$stage/openvysor"
    cp native/resources/icon.png "$stage/openvysor.png"
    desktop_entry > "$stage/openvysor.desktop"
    tar -C "$out" -czf "$out/$name.tar.gz" "$name"
    build_deb
    ;;
  macos-*)
    cp native/resources/openh264-LICENSE.txt "$stage/"
    app="$stage/OpenVysor.app/Contents"
    mkdir -p "$app/MacOS" "$app/Resources"
    cp "$built" "$app/MacOS/OpenVysor"

    iconset="$out/OpenVysor.iconset"
    mkdir -p "$iconset"
    # Every size macOS asks for, from a 1024 px master, with the @2x files Retina screens use.
    for size in 16 32 128 256 512; do
      sips -z "$size" "$size" native/resources/macos-icon.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
      double=$((size * 2))
      sips -z "$double" "$double" native/resources/macos-icon.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
    done
    iconutil -c icns "$iconset" -o "$app/Resources/OpenVysor.icns"
    rm -rf "$iconset"

    cat > "$app/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>OpenVysor</string>
  <key>CFBundleDisplayName</key><string>OpenVysor</string>
  <key>CFBundleIdentifier</key><string>io.github.sahinurdev.openvysor</string>
  <key>CFBundleExecutable</key><string>OpenVysor</string>
  <key>CFBundleIconFile</key><string>OpenVysor</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSLocalNetworkUsageDescription</key>
  <string>OpenVysor finds and connects to Android phones on your Wi-Fi for wireless mirroring.</string>
  <key>NSBonjourServices</key>
  <array>
    <string>_adb-tls-pairing._tcp</string>
    <string>_adb-tls-connect._tcp</string>
    <string>_adb._tcp</string>
  </array>
</dict>
</plist>
PLIST
    # With MACOS_SIGN_IDENTITY (a "Developer ID Application" certificate in the keychain)
    # the app is signed for Gatekeeper; with APPLE_ID, APPLE_TEAM_ID and
    # APPLE_APP_PASSWORD as well, Apple notarizes it so macOS opens it with no warning.
    # Without them it gets an ad-hoc signature, since Apple Silicon refuses to run a
    # bundle with no signature at all.
    identity="${MACOS_SIGN_IDENTITY:-}"
    if [ -n "$identity" ]; then
      codesign --force --options runtime --timestamp --sign "$identity" "$stage/OpenVysor.app"
    else
      codesign --force --deep --sign - "$stage/OpenVysor.app"
    fi
    notarize=""
    if [ -n "$identity" ] && [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ] && [ -n "${APPLE_APP_PASSWORD:-}" ]; then
      notarize=1
      ditto -c -k --keepParent "$stage/OpenVysor.app" "$out/notarize.zip"
      xcrun notarytool submit "$out/notarize.zip" --wait \
        --apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD"
      rm "$out/notarize.zip"
      xcrun stapler staple "$stage/OpenVysor.app"
    fi
    (cd "$out" && ditto -c -k --keepParent "$name" "$name.zip")
    build_dmg
    if [ -n "$identity" ]; then
      codesign --force --timestamp --sign "$identity" "$out/$name.dmg"
    fi
    if [ -n "$notarize" ]; then
      xcrun notarytool submit "$out/$name.dmg" --wait \
        --apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD"
      xcrun stapler staple "$out/$name.dmg"
    fi
    ;;
  *)
    echo "unknown platform: $platform" >&2
    exit 1
    ;;
esac

rm -rf "$stage"
ls -l "$out"
