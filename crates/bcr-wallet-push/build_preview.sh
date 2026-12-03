#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CRATE=bcr-wallet-push
LIB=libbcr_wallet_push.a
RSS_LIMIT_KB=24576
OUT="${OUT_DIR:-$ROOT/target/ios-preview}"
IOS_TARGETS=(aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios)

cd "$ROOT"

host() {
  cargo build --release -p "$CRATE" --lib
  local lib="$ROOT/target/release/$LIB" syms bad nm_flags=(-g --defined-only)
  nm --help 2>&1 | grep -- --no-llvm-bc >/dev/null && nm_flags+=(--no-llvm-bc)
  syms="$( (nm "${nm_flags[@]}" "$lib" 2>/dev/null || true) | awk 'NF==3 {print $3}')"

  local exported
  exported="$( (grep -E '^_?bcr_push_' <<<"$syms" || true) | sed 's/^_//' | sort -u | tr '\n' ' ')"
  if [ "$exported" != "bcr_push_preview bcr_push_preview_free " ]; then
    echo "unexpected exported symbols: $exported" >&2
    exit 1
  fi
  bad="$(grep -E 'wallet_ffi|bcr_wallet_(api|persistence|transport|ffi)|frb_|flutter_rust_bridge|redb|reqwest' <<<"$syms" || true)"
  if [ -n "$bad" ]; then
    echo "wallet symbols linked into the preview library:" >&2
    echo "$bad" >&2
    exit 1
  fi

  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
  cargo run --release -p "$CRATE" --example gift_wrap -- "$work"
  [ "$(wc -c <"$work/event.json")" -le 65536 ]
  cat >"$work/main.c" <<'C'
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
extern char *bcr_push_preview(const unsigned char *, size_t, const unsigned char *, size_t, const char *);
extern void bcr_push_preview_free(char *);
static unsigned char *slurp(const char *path, size_t *len) {
  FILE *f = fopen(path, "rb");
  if (!f) exit(2);
  unsigned char *buf = malloc(1 << 20);
  *len = fread(buf, 1, 1 << 20, f);
  fclose(f);
  return buf;
}
int main(int argc, char **argv) {
  size_t klen, elen;
  if (argc != 3) return 2;
  unsigned char *key = slurp(argv[1], &klen);
  unsigned char *event = slurp(argv[2], &elen);
  char *text = bcr_push_preview(key, klen, event, elen, "testnet");
  if (!text) return 1;
  if (!strstr(text, "\"kind\":\"contact_payment\"")) return 3;
  puts(text);
  bcr_push_preview_free(text);
  return 0;
}
C
  cc -O2 -o "$work/preview" "$work/main.c" "$lib" -lpthread -ldl -lm

  local kb
  kb="$(python3 - "$work/preview" "$work/key.bin" "$work/event.json" <<'PY'
import resource, subprocess, sys
subprocess.run(sys.argv[1:], check=True, stdout=subprocess.DEVNULL)
rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
print(rss // 1024 if sys.platform == "darwin" else rss)
PY
)"
  echo "max RSS: ${kb} KB (limit ${RSS_LIMIT_KB} KB)"
  [ "$kb" -lt "$RSS_LIMIT_KB" ]
}

ios() {
  export PATH="$HOME/.cargo/bin:$PATH"
  local targets=() t
  case "${PLATFORM_NAME:?run from Xcode}" in
    iphoneos) targets=(aarch64-apple-ios) ;;
    iphonesimulator)
      for arch in ${ARCHS:-arm64}; do
        case "$arch" in
          arm64) targets+=(aarch64-apple-ios-sim) ;;
          x86_64) targets+=(x86_64-apple-ios) ;;
        esac
      done ;;
    *) echo "unsupported platform $PLATFORM_NAME" >&2; exit 2 ;;
  esac
  local libs=()
  for t in "${targets[@]}"; do
    rustup target add "$t"
    cargo build --release -p "$CRATE" --lib --target "$t"
    libs+=("target/$t/release/$LIB")
  done
  mkdir -p "$OUT/$PLATFORM_NAME"
  lipo -create "${libs[@]}" -output "$OUT/$PLATFORM_NAME/$LIB"
}

case "${1:-}" in
  --host) host ;;
  ios) ios ;;
  *) echo "usage: $0 --host|ios" >&2; exit 2 ;;
esac
