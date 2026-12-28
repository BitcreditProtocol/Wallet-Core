# Wallet Core

Bitcredit wallet core in Rust

## CLI

1. git clone git@github.com:BitcreditProtocol/Wallet-Core.git
2. install just (https://github.com/casey/just)
3. Use wallet:

Set configs in crates/bcr-wallet-cli/alice.toml

To reset just rm crates/bcr-wallet-cli/alice.db

```
// with $id = ddfb860cf982e17b6a45ce073823bf722d903c8a176de99e786c7f8b582dd6d6
just cli -w alice restore_wallet $id

just cli -w alice add_wallet $id --default-unit eur

just cli -w alice info

just cli -w alice receive $id $token

just cli -w alice send_payment $id $token

just cli -w alice request_payment $id 150

just cli -w alice melt $id 1000 $btcaddress

just cli -w alice mint $id 1200

just cli -w alice pay_by_token $id 100

just cli -w alice reclaim $id $txid
```

### Output modes

By default the CLI is made for humans: results and logs are written to stderr as readable text.

With `--json`, every command writes one JSON document to stdout instead, so scripts and tests can
parse it. Logs stay on stderr, and a failing command exits non-zero with an empty stdout. The flag is
global, so it works before or after the subcommand:

```
just cli -w alice --json info
just cli -w alice mint $id 1200 --json
```

## wallet_ffi

Rust<>Flutter FFI for [Wallet-Core](https://github.com/BitcreditProtocol/Wallet-Core/)

## Prerequisites

* Install Rust through [rustup](https://rustup.rs). The build hook installs
  the toolchain and targets pinned in `crates/bcr-wallet-ffi/rust-toolchain.toml`.
* Install Flutter 3.50.0 or newer
* `cargo install flutter_rust_bridge_codegen --version 2.13.0` (only to regenerate bindings)
* For Android builds: an Android NDK, r27 or newer

## Generate bindings

```bash
flutter_rust_bridge_codegen generate
```

## How the Rust library is built

`wallet_ffi` is a Dart package with a [build hook](https://dart.dev/tools/hooks)
(`hook/build.dart`), not a Flutter plugin: it has no `android/`, `ios/`,
`macos/`, `linux/` or `windows/` folders, no CocoaPods podspec and no Swift
package. When an app builds, Flutter runs the hook for each target. The hook
compiles `crates/bcr-wallet-ffi` with cargo (through
[`flutter_rust_bridge_hooks`](https://pub.dev/packages/flutter_rust_bridge_hooks)
and `native_toolchain_rust`), or downloads a signed precompiled binary. Flutter
then bundles the result as a dynamic library. On iOS and macOS it becomes
`wallet_ffi.framework`, which Flutter signs and embeds. Android 64-bit
libraries are linked for 16 KB pages, and the hook checks this.

## Import this package

This package can be imported as follows:

In `pubspec.yaml`:

```yaml
   wallet_ffi:
     git:
       url: git@github.com:BitcreditProtocol/Wallet-Core.git
       ref: vx.x.x
```

The `ref` can either be a commit hash, a branch or a tag.

### Precompiled binaries

`.github/workflows/cd_precompiled.yml` publishes signed precompiled binaries
for iOS (device and simulator, iOS 15+), macOS (13+) and Android (API 24+) to a
`precompiled_<crate hash>` release. The crate hash covers every file in every
workspace crate's directory (path and content, except `target/` and hidden
entries other than `.cargo/`), the workspace `Cargo.toml`, `Cargo.lock` and
`.cargo/config.toml`, `rust-toolchain.toml` and `precompiled_binaries.yaml`.
Contents are hashed byte for byte, except that a CRLF in UTF-8 text counts
as LF, so a Windows checkout gets the same hash. Any change there, such as a
new migration file or a removed final newline, gets new binaries. Android
binaries are linked with NDK 28.2.13676358, Flutter 3.50's default. The hook verifies each download against the
Ed25519 `public_key` in `precompiled_binaries.yaml`. If no signed binary
exists for the target, or an Android app's `minSdk` is below 24 (Flutter
accepts 23), the hook builds locally with cargo instead.

The library is built for iOS 15 and macOS 13 either way: Flutter passes those
fixed versions to build hooks, whatever the app declares. Apps must declare at
least iOS 15 and macOS 13 as deployment targets.

Precompiled binaries are used when the app opts in, or when rustup is not
installed. To opt in (for example in app CI), add to the app's `pubspec.yaml`:

```yaml
hooks:
  user_defines:
    wallet_ffi:
      use_precompiled_binaries: true
```

Set it to `false` to always build locally. The old `cargokit_options.yaml` and
`CARGOKIT_USE_PRECOMPILED_BINARIES` no longer have any effect.

The hook runs with a reduced environment: Flutter passes it only an allowlist
of variables (`PATH`, `HOME`, `TMPDIR`, `CARGO_*`, `RUSTUP_*`, proxy settings
and a few others), so it cannot reach an SSH agent (`SSH_AUTH_SOCK`). The
crate's git dependencies are fetched over HTTPS, but if your git config
rewrites GitHub HTTPS URLs to SSH (`url.<base>.insteadOf`), cargo's fetch
inside the hook can fail with a `publickey` error. Running `cargo fetch` once
from a normal shell in this repository (or the package's pub-cache checkout)
fills cargo's git cache, after which the hook builds. Opting in to precompiled
binaries avoids the fetch on the platforms that have them.

To publish binaries for the current sources, the workflow runs
`tool/precompile_binaries.dart`, a standalone Dart package. Run
`dart run precompile_binaries.dart --print-hash` in `tool/` to print the crate
hash.

Call `RustLib.init()` without an `externalLibrary`: flutter_rust_bridge then
opens `wallet_ffi.framework/wallet_ffi` (iOS, macOS) or `libwallet_ffi.so` /
`wallet_ffi.dll`. Flutter embeds the framework but does not link it into the
app, so `ExternalLibrary.process(...)` finds no symbols.

That applies to the app. Under `flutter test` on a desktop host the hook-built
library is in `build/native_assets/<os>/` (for example
`build/native_assets/linux/libwallet_ffi.so` or
`build/native_assets/macos/libwallet_ffi.dylib`), where the default loader
does not look. Tests that call into Rust must either set
`FRB_DART_LOAD_EXTERNAL_LIBRARY_NATIVE_LIB_DIR` to that directory or pass
`externalLibrary: ExternalLibrary.open(<path>)` to `RustLib.init`.

`dart run` first runs the build hooks of the program's dependency graph for
the host platform. A script in the app, such as `dart run bin/tool.dart`,
depends on `wallet_ffi` through the app, so it runs this hook; a package
executable runs it only if that executable's package depends on `wallet_ffi`
(`dart run build_runner` does not). No Linux or Windows binaries are
published, so on those hosts the hook needs rustup and compiles the Rust
library, which takes minutes the first time.

Then, in `main.dart`:

```dart
import 'package:wallet_ffi/wallet_ffi.dart';

/// Call once at startup, after `WidgetsFlutterBinding.ensureInitialized()`,
/// with a `WalletFfiConfig` built from the app's settings (database folder,
/// log level, job intervals, mnemonics, Esplora URLs, ...).
Future<void> startWallet(WalletFfiConfig conf) async {
  await RustLib.init();
  await initWalletFfi(conf: conf);
}
```

### iOS push preview

The `bcr-wallet-push` crate is for the notification service extension (about 24 MB memory
limit). The extension target runs `crates/bcr-wallet-push/build_preview.sh ios` in a build
phase before compiling, which builds the crate alone for the SDK being built into
`target/ios-preview/<sdk>/libbcr_wallet_push.a`, links that library and has
`crates/bcr-wallet-push/include` in its header search paths; the committed header
`bcr_wallet_push.h` there declares its only exports, `bcr_push_preview` and
`bcr_push_preview_free`. `bcr_push_preview` takes the concatenated 32-byte Nostr secret keys,
the gift wrap JSON and the network name (`bitcoin`, `testnet`, `testnet4`, `signet`, `regtest`)
and returns the preview, which the caller frees with `bcr_push_preview_free`. The preview is
JSON with `title`, `body`, `kind` and `amount`; `kind` and `amount` are null unless the event
is verified. `crates/bcr-wallet-push/build_preview.sh --host` builds the host static library, checks
its exported symbols and checks that a call stays under 24576 KB RSS.

Keychain: the app stores the Nostr secret keys, and only those, in a keychain
shared access group readable by the extension, with accessibility
`kSecAttrAccessibleAfterFirstUnlock`. The extension shows a generic alert until
the app adds one. The exported Nostr key also encrypts the wallet's stored
proofs, so the extension must never get the database file: with the key and the
file together, the bearer e-cash can be read and spent.
