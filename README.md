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

* Install Rust
* Install Flutter
* `cargo install flutter_rust_bridge_codegen`

## Generate bindings

```bash
flutter_rust_bridge_codegen generate
```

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

This package publishes signed precompiled iOS and Android Rust binaries from
`.github/workflows/cd_precompiled.yml`. App CI can opt in by adding
`cargokit_options.yaml` at the Flutter app root:

```yaml
use_precompiled_binaries: true
```

Alternatively set `CARGOKIT_USE_PRECOMPILED_BINARIES=true` in the app build
environment. Cargokit falls back to a local Rust build if a signed binary for
the current crate hash and target is not available.

### iOS push preview

The `bcr_wallet_push` pod (`ios/bcr_wallet_push.podspec`) is for the notification service
extension (about 24 MB memory limit). Its build phase runs `ios/build_preview.sh ios`, which
builds `bcr-wallet-push` alone for the SDK being built into
`target/ios-preview/<sdk>/libbcr_wallet_push.a`; the committed header
`ios/push/bcr_wallet_push.h` declares its only exports, `bcr_push_preview` and
`bcr_push_preview_free`. `ios/build_preview.sh --host` builds the host static library, checks
its exported symbols and checks that a call stays under 24576 KB RSS.

Keychain: the app stores the Nostr secret keys, and only those, in a keychain
shared access group readable by the extension, with accessibility
`kSecAttrAccessibleAfterFirstUnlock`. The extension shows a generic alert until
the app adds one. The exported Nostr key also encrypts the wallet's stored
proofs, so the extension must never get the database file: with the key and the
file together, the bearer e-cash can be read and spent.

Then, in `main.dart`:

```dart
import 'package:wallet_ffi/wallet_ffi.dart';

void main() async {
  WidgetsFlutterBinding.ensureInitialized();
  final conf = WalletFfiConfig(dbFolderPath: '..db directory..');
  await RustLib.init();

  await initWalletFfi(conf: conf);
  runApp(const MyApp());
}
```
