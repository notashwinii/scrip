# Releasing Scrip

[GitHub Releases](https://github.com/notashwinii/scrip/releases) is the download page for the
Linux and Android builds.

## Preview builds

Workflow artifacts are ZIP files that expire after 14 days.

| Platform | Workflow and artifact | Notes |
| --- | --- | --- |
| Linux x86-64 | Run [Linux packages](https://github.com/notashwinii/scrip/actions/workflows/linux.yml) by hand: `Scrip-linux-x86_64` | A `.deb` and an `.AppImage`, both with `scrip` and `scripd`. |
| Android 10+ | Run [Android](https://github.com/notashwinii/scrip/actions/workflows/android.yml) by hand: `Scrip-android-arm64-debug`, `Scrip-android-release-unsigned` | The debug APK installs as it is. It has a different signing key from the published APK, so switching between them means uninstalling, which erases that phone's clips. |
| iOS 15+ | Every [iOS](https://github.com/notashwinii/scrip/actions/workflows/ios.yml) run: `Scrip-unsigned-ipa` | Must be signed before it can be installed. |

## Publishing a release

1. Pick a green commit on `main` and run the Linux packages and Android workflows on it, once the
   Android run started by the push has finished: a second one on the same branch cancels the first.
2. Test the packages themselves. Start the desktop app where no `scripd` is running and add a
   clip. Sign the release APK, start it, pair it with Linux, send a clip each way, and open
   and close the QR scanner: the release build is shrunk, so a debug build passing is not enough.
3. Sign the arm64 release APK with the release key (`zipalign`, then `apksigner`, as in the
   [README](../README.md#build-and-install)). The key is never stored in this repository or in
   CI. Every update must use the same key.
4. Create a GitHub prerelease tagged with the version in `tauri.conf.json`, with the `.deb`, the
   `.AppImage`, the signed APK and a `SHA256SUMS` file.

An Android update needs a version code at least as high as the installed one, which follows from
the version in `tauri.conf.json`, so raise the version for each release.

## Before the app stores

Both stores need a privacy policy, privacy disclosures and screenshots. Google Play also needs a
signed App Bundle and a current target SDK; Apple needs a signed build in App Store Connect and
an answer on encryption export compliance.
