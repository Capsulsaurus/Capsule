# capsule-swift

The native client for iPhone, iPad and Mac, in Swift 6 with SwiftUI. It is **deferred** until the core and the command
line are proven, its CI jobs are disabled, and most screens run on mock data.

## Two lanes

| Lane | How | What backs the data |
| --- | --- | --- |
| **Mock** (default) | `mise run setup-swift` | `CapsuleMock`, in-memory adapters with a scenario switch. Needs only Xcode |
| **FFI** | `mise run setup-swift-ffi` | The Rust core over UniFFI, through `CapsuleCatalogFFI` |

Both compile against the protocols in `CapsulePorts`, so a signature change breaks both. `-mock-scenario <name>` selects the
mock world; `MockScenario` lists the names. The modules are in `Modules/`, and the client contract is
[Clients](../capsule-docs/src/content/docs/design/clients.md).

## Development

Prerequisites: macOS, Xcode 26+, and [mise](https://mise.jdx.dev). **No Rust
toolchain is required for the default lane.**

```sh
cd capsule-swift
mise install            # installs tuist, swiftlint, swiftformat, xcbeautify
mise run setup-swift    # `tuist generate` — that is all the mock lane needs
open Capsule.xcworkspace
```

To work on the Rust-backed half instead:

```sh
mise run setup-swift-ffi   # build-ffi-apple, then TUIST_FFI=1 tuist generate
```

### Checks

```sh
mise run check-swift    # format + lint + tests on macOS, iOS, and iPadOS
```

Re-run `mise run build-ffi-apple` whenever the Rust core changes. The generated
Xcode project/workspace and the `.ffi/` build output are not committed.

## Running on the Mac

The Mac build needs no simulator at all — it is the fastest way to see a change:

```sh
xcodebuild -workspace Capsule.xcworkspace -scheme Capsule \
           -configuration Debug -destination 'platform=macOS' \
           CODE_SIGNING_ALLOWED=NO build | mise exec -- xcbeautify

open "$(find ~/Library/Developer/Xcode/DerivedData -name 'Capsule.app' \
        -path '*Debug*' -not -path '*iphonesimulator*' | head -1)"
```

Or select **My Mac** in the scheme selector and press **⌘R**.

## Regenerating the Screenshots

`mise run screenshot-ios` regenerates `images/readme-hero-{light,dark}.png`, a
screenshot of the Library timeline:

1. Fetches the CC0 seed photos pinned in `xtask/screenshot/seed.toml` into
   `target/screenshot/cache/`. The first run downloads about 335 MB; later
   runs use the cache.
2. Builds the app and erases a dedicated `Capsule README` simulator (iPhone
   17 Pro, newest iOS 26.x). It then imports the photos, grants Photos access,
   and pins the status bar to 9:41.
3. Captures the Library timeline in light and dark, then composites each
   capture with its screen mask and a soft shadow.

Re-running is safe. Every run starts from an erased simulator, and the seed set
is byte-reproducible for a given anchor day on a given machine (the task prints
its digest). Capture dates are relative to the run date, and the app titles
sections against the real clock, so a run on a different day re-dates the
headers. A run in early January warns when some sections would carry a year
suffix. To change the photos, edit the manifest. Its header explains the
ordering and date rules, and a unit test enforces them.

## Running on the iOS Simulator

After `mise run setup-swift`, pick a simulator and launch the app from the
command line. The app needs an iOS 26 runtime; if `xcodebuild` reports no
simulator destinations, run `xcodebuild -downloadPlatform iOS` (no sudo).

```sh
# List available simulators — find the UDID for the device you want
xcrun simctl list devices available

# Boot a simulator (replace the UDID with one from the list above)
xcrun simctl boot "iPhone 16 Pro"

# Open Simulator.app so you can see the screen
open -a Simulator

# Build and install in one step (Debug, simulator)
xcodebuild -workspace Capsule.xcworkspace \
           -scheme Capsule \
           -configuration Debug \
           -destination 'platform=iOS Simulator,name=iPhone 16 Pro' \
           CODE_SIGNING_ALLOWED=NO \
           | mise exec -- xcbeautify

# Install the built .app into the booted simulator and launch it
APP_PATH=$(find ~/Library/Developer/Xcode/DerivedData -name "Capsule.app" \
           -path "*Debug-iphonesimulator*" 2>/dev/null | head -1)
xcrun simctl install booted "$APP_PATH"
xcrun simctl launch booted com.justin13888.capsule.Capsule
```

Or skip the CLI and just press **⌘R** inside Xcode with a simulator destination
selected — it handles build, install, and launch in one action.

## Running on a Physical iPhone

### 1. Configure code signing

The project names no team, so you supply your own and nothing about it is committed.
Set your 10-character Apple Developer Team ID, from
[developer.apple.com](https://developer.apple.com/account), in your shell:

```sh
export DEVELOPMENT_TEAM=XXXXXXXXXX
```

The command below passes it to `xcodebuild`. In Xcode, choose the team instead under
**Signing & Capabilities** of the `Capsule` target; `mise run generate-swift` writes the
project afresh, so choose again after it.

The bundle identifier is `bundlePrefix` in `Project.swift`. Change it if your team
cannot register that one.

### 2. Trust the developer certificate on the device

On first install: **Settings → General → VPN & Device Management → [your Apple
ID] → Trust**. Without this step the app will refuse to launch.

### 3. Build and install over USB (command line)

Plug in the iPhone, unlock it, and trust the Mac if prompted.

```sh
# Find your device UDID
xcrun devicectl list devices

# Build for the real device
xcodebuild -workspace Capsule.xcworkspace \
           -scheme Capsule \
           -configuration Debug \
           -destination 'platform=iOS,id=<device-udid>' \
           -allowProvisioningUpdates \
           DEVELOPMENT_TEAM="$DEVELOPMENT_TEAM" \
           | mise exec -- xcbeautify
```

Xcode signs and deploys the app automatically when a valid team is set. After
the build succeeds the app appears on the home screen.

### 4. Wireless install (optional)

Enable **Settings → Privacy & Security → Developer Mode** (iOS 16+) and pair
the device in **Xcode → Window → Devices and Simulators → Connect via network**.
After pairing you can unplug the cable and use the same `xcodebuild` command
with the device UDID — Xcode will push over Wi-Fi.

### 5. Quick iteration from Xcode

Select your iPhone from the scheme selector in the toolbar and press **⌘R**.
Xcode builds, signs, deploys, and attaches the debugger in one step. Use
**⌘⇧<** (Edit Scheme) to switch between Debug and Release builds.
