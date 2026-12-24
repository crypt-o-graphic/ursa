# Ursa for Android

Expo SDK 58 + UniFFI. The Rust core is crate `ursa-ffi` (`crates/ursa-ffi`): `ursa-client`, the
same device code the Windows host and the CLI run, behind a typed UniFFI interface. The local Expo
module `modules/ursa-core` wraps it in Kotlin and adds what only Android can do.

## Build

The core's library and Kotlin bindings are built, not committed (both are git-ignored, so they
cannot disagree):

```sh
# Android NDK (ANDROID_NDK_HOME), cargo-ndk, and the rustup targets
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk
bash apps/android/scripts/build-core.sh            # arm64-v8a and x86_64
```

Then, from `apps/android`:

```sh
bun install
bunx expo run:android          # a dev build on a phone or emulator
bunx tsc --noEmit && bunx eslint src
```

CI (`.github/workflows/release-android.yml`) does all of it and keeps the APK as an artifact;
a push to main with a `feat`/`fix` touching the app or the core releases `android-vX.Y.Z`.

The share gateway new accounts make links with is baked in at build time from
`URSA_DEFAULT_GATEWAY` (release builds: the repository variable of that name, currently
`https://share.junephilip.com`). Without it an account sets its gateway in the app first.

## How it is put together

- `src/core/`: the app's state, as small external stores (`state.ts`) that components read with
  selectors, so an upload's progress re-renders the strip that shows it and nothing else.
  `session.ts` starts the core with the stored root and decides the phase (onboarding, offline,
  ready), retrying quietly while the nodes are out of reach; `library.ts` holds the file list and
  batches (delete, save); `uploads.ts` the upload queue and camera-roll backup; `camera-roll.ts` reads the
  phone's own photos for it; `lifecycle.ts`
  ties them together and to the app coming back on screen.
- Long work (uploads, deletes, saves, a protection switch, a repair) goes on with the app off
  screen: `running.ts` tracks it, and `WorkService.kt` is a foreground service that keeps the
  process (and so the JavaScript) running and shows the progress. JavaScript timers stop off
  screen, so nothing such work depends on may use `setTimeout`; wait with `Ursa.waitForNetwork`.
  The upload queue is also on disk, and picks up where it was if Android ends the process anyway.
- `src/app/_layout.tsx`: one screen per phase, behind `Stack.Protected` guards. `starting` is the
  only unguarded screen, so a phase change always falls back to it and it forwards to the phase's
  start (before, the fallback could be the QR scanner).
- `src/ui/gallery/`: the photo grid. Pinch to zoom (day groups, then months), hold and drag to
  select, a date scrubber on the right edge; the whole layout is computed up front (`layout.ts`)
  so offsets, dates and the item under a finger are lookups, not measurements.
- `src/core/settings.ts`: the account root and the relay token live in the Android Keystore
  through expo-secure-store; the relays default to the ones the Windows app uses.
- `src/ui/kit.tsx`: Material 3 pieces. Colours come from the wallpaper (Material You,
  `useMaterialColors`), the switches and progress indicators are Jetpack Compose (`@expo/ui`),
  the tab bar is Android's own (`NativeTabs`).
- `modules/ursa-core`: `UrsaCoreModule.kt` (the Expo module), `index.ts` (its typed API).
- `scripts/make-icons.py` draws the launcher icons from the Windows logo's constellation.
