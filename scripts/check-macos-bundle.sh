#!/usr/bin/env bash
# Check that a built Ember.app can still ask for the microphone and camera.
#
#   scripts/check-macos-bundle.sh [target/Ember.app]
#
# A terminal is the "responsible" app for everything run in it, so macOS asks
# in Ember's name when a shell, ffmpeg or a dictation tool opens the
# microphone. That needs a usage string in Info.plist and, under the hardened
# runtime, an entitlement in the signature. If either is missing, macOS
# silently denies access and never prompts. This runs at the end of
# scripts/bundle-macos.sh and in CI, so a packaging change cannot drop them.
set -euo pipefail

APP="${1:-target/Ember.app}"
PLIST="${APP}/Contents/Info.plist"
fail=0

[[ -f "${PLIST}" ]] || { echo "✗ ${PLIST} not found" >&2; exit 1; }

for key in NSMicrophoneUsageDescription NSCameraUsageDescription; do
  val="$(plutil -extract "${key}" raw -o - "${PLIST}" 2>/dev/null || true)"
  if [[ -z "${val}" ]]; then
    echo "✗ Info.plist is missing ${key}" >&2
    fail=1
  fi
done

ENT="$(mktemp)"
trap 'rm -f "${ENT}"' EXIT
if ! codesign -d --entitlements "${ENT}" --xml "${APP}" 2>/dev/null || [[ ! -s "${ENT}" ]]; then
  echo "✗ ${APP} is signed without entitlements" >&2
  fail=1
else
  for key in com.apple.security.device.audio-input com.apple.security.device.camera; do
    # plutil reads dots as a key path, so escape them in the entitlement name.
    if [[ "$(plutil -extract "${key//./\\.}" raw -o - "${ENT}" 2>/dev/null || true)" != "true" ]]; then
      echo "✗ signature lacks entitlement ${key}" >&2
      fail=1
    fi
  done
fi

if [[ "${fail}" != 0 ]]; then
  echo "✗ ${APP} cannot ask for the microphone or camera (see crates/ember-app/macos/Ember.entitlements)" >&2
  exit 1
fi
echo "✓ ${APP} declares microphone + camera use and is signed with both entitlements"
