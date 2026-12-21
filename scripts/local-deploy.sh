#!/bin/sh
# Build the .app, sign it with the Developer ID certificate, notarize and staple it, and move it to
# /Applications. macOS only. The build and notarization follow cyberneura/stashling's
# local-deploy.sh; the lock and the swap below are this script's own.
set -eu

cd "$(dirname "$0")/.."
[ "$(uname -s)" = Darwin ] || { echo "macOS is required." >&2; exit 1; }

# notarize-app.sh requires a signature with this certificate, so it cannot be changed by an
# environment variable. Keep signing with the same certificate: macOS ties granted permissions
# (folder access, keychain items) to the signature, and treats a build signed otherwise as another app
SIGN_IDENTITY="Developer ID Application: Cyberneura K.K. (2YN5TLNQ9J)"
NOTARY_PROFILE="${NOTARY_PROFILE:-cyberneura-notary}"
DEST_DIR="${DEST_DIR:-/Applications}"

product_name="$(node -p "require('./src-tauri/tauri.conf.json').productName")"
target_dir="$(pwd -P)/src-tauri/target"
bundle="$target_dir/release/bundle/macos/${product_name}.app"
dest="${DEST_DIR}/${product_name}.app"
staging="${dest}.new"
previous="${dest}.old"

lock="${dest}.deploy-lock"
take_lock() {
    mkdir "$lock" 2>/dev/null || return 1
    echo $$ > "$lock/pid"
}
lock_owner_is_gone() {
    owner="$(cat "$lock/pid" 2>/dev/null || true)"
    # No pid yet means its owner has only just created it
    [ -n "$owner" ] && ! kill -0 "$owner" 2>/dev/null
}
if ! take_lock; then
    # Reclaiming is checked and done under its own lock: two runs that both saw the dead owner
    # would otherwise each remove "the stale lock", the second one removing the lock the first
    # had just taken
    reclaim="${lock}.reclaim"
    if lock_owner_is_gone && mkdir "$reclaim" 2>/dev/null; then
        if lock_owner_is_gone; then
            rm -rf "$lock"
        fi
        rmdir "$reclaim"
    fi
    if ! take_lock; then
        echo "Another local deploy is running (remove $lock if it is not)." >&2
        exit 1
    fi
fi

# The swap below moves the installed version aside before putting the new one in place. If
# the script stops in between (an interrupt, or a run that was killed), the app would be
# missing with the old version left next to it, so it is put back on exit and on the next start
restore_previous() {
    if [ -e "$previous" ] && [ ! -e "$dest" ]; then
        mv "$previous" "$dest"
    fi
}
trap 'restore_previous; rm -rf "$lock"' EXIT
trap 'exit 130' INT TERM
restore_previous

# Without notarization credentials, fail before spending time on the build. Checked after the
# restore above, so a failure here never leaves the app missing from DEST_DIR
xcrun notarytool history --keychain-profile "$NOTARY_PROFILE" --output-format json >/dev/null

rm -rf "$bundle"
(
  # Notarize once after the build using the Keychain credentials; do not let Tauri notarize, and
  # do not let a certificate exported in the shell replace the Keychain identity.
  # `pnpm exec tauri`, not `pnpm tauri`: the package.json script sets the signing identity inline,
  # which would win over the one given here. CARGO_TARGET_DIR is pinned so that a value exported
  # in the shell cannot move the bundle away from the path read below
  unset APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID APPLE_API_KEY APPLE_API_ISSUER APPLE_API_KEY_PATH \
    APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD
  APPLE_SIGNING_IDENTITY="$SIGN_IDENTITY" CARGO_TARGET_DIR="$target_dir" \
    pnpm exec tauri build --bundles app --config '{"bundle":{"macOS":{"hardenedRuntime":true}}}'
)
codesign --verify --deep --strict "$bundle"
bash scripts/notarize-app.sh "$bundle" "$NOTARY_PROFILE"

# The build output may be on another volume, and that move can fail halfway, so it goes to a
# staging path next to the destination first. The swap after it is two renames on one volume,
# and the old version is put back if the second one fails
rm -rf "$staging" "$previous"
mv "$bundle" "$staging"
# Check what is about to be installed, not only the copy in the build output
codesign --verify --deep --strict "$staging"
xcrun stapler validate "$staging"
if [ -e "$dest" ]; then
    mv "$dest" "$previous"
fi
if ! mv "$staging" "$dest"; then
    restore_previous
    echo "Could not move the new build into place; the previous version was kept." >&2
    exit 1
fi
rm -rf "$previous"

echo "Deployed (notarized): $dest"
codesign -dv --verbose=2 "$dest" 2>&1 | grep '^Authority=' | head -1
spctl -a -vv "$dest" 2>&1 || true
echo "If ${product_name} is running, restart it to use the new build."
