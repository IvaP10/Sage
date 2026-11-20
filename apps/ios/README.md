# Sage Companion for iPhone

Sage Companion sends and receives selected files and HTTPS links over a direct connection to Sage on a Mac. The companion requires iOS 17 or later. It keeps an inbox of verified receipts on the phone.

## Build and install

Open `SageCompanion.xcodeproj` in Xcode 16 or later. Use a development team and bundle identifier whose provisioning profile includes the Data Protection capability with `NSFileProtectionComplete`. The project builds the shared Rust library before linking the app. Install the workspace's Rust toolchain with rustup and add the destination library target.

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
```

For an Intel simulator, add `x86_64-apple-ios`. Select the iPhone as the run destination and build the `SageCompanion` scheme. Full Xcode and its iOS SDK are required to build and install the SwiftUI application. [Data Protection entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.default-data-protection)

## Pair and share

1. Connect both devices to the same local network and keep Sage in the foreground. On the Mac, open **File → Share with paired device… → Pair a device…** and create a QR invitation.
2. Scan it in the iPhone app or paste the temporary invitation. Compare the Mac fingerprint and allow Local Network access when iOS asks. If the invitation expires, create a new one. [Apple local network privacy](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy)
3. Compare the code shown on both devices and confirm it on each. When sending, choose one file or enter an HTTPS link, then review what Sage prepared. The receiving device must accept that offer before Sage releases the content.
4. Use **Received** to review a stored link before opening it or export a verified file copy through Files. A delivery receipt means the receiving Sage app verified the stored bytes.

## Reconnect

In **Share with paired device** on the Mac, choose **Allow paired connections**. On the iPhone, tap **Reconnect to Mac** by the saved fingerprint. The two apps use Bonjour on the local network to find the listening address. Sage checks both stored identities and the pairing secret before opening a new sharing session. Each transfer still needs its own review. [Apple local network privacy](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy)

**Stop accepting connections** closes the Mac’s listening endpoint. The global **Stop** also closes active sharing sessions. Device names and defaults belong to the user’s Sage profile.

Sage uses a private app directory excluded from backups. The device build checks complete file protection before initializing its signing identity, peer trust and inbox. The shared Rust protocol binds reviews to exact devices, offers and bytes. Backgrounding ends the live session. Stored files and links stay in the inbox, with explicit controls for viewing and exporting.

## Headless verification

The Rust bridge and the macOS peer can transfer files and links in both directions on a single Mac. The test checks both confirmation steps, wrong reviews, a changed original after selection, exact receipt digests, staged export, reopening the inbox, and reconnecting from the stored pairing.

```sh
SAGE_DIRECT_PAIRING_TEST_IPV4="$(ipconfig getifaddr en0)" \
  cargo test --locked -p sage-companion-mobile -- --include-ignored
```

Use the active private IPv4 interface if it differs. The test uses an explicit address. Bonjour discovery, camera scanning, iOS file protection, system file import/export, signing and physical-device delivery require native acceptance.
