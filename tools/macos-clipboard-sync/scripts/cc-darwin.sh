#!/bin/bash
# 只在 Linux 上做 macOS 目标类型检查时用（cargo check --target aarch64-apple-darwin）。
# macOS 本机构建不需要它，也绝不该在 macOS 上设置 CC_aarch64_apple_darwin。
#
# 本机的 cc 是个 zig 包装，但把目标写死成 x86_64-linux-gnu；这里把 cc-rs 传来的
# Apple 目标名翻成 zig 认得的名字，并丢掉 zig 不接受的 clang 专属开关。
ZIG=${ZIG:-$HOME/.local/zig/zig}
args=()
target=aarch64-macos
for arg in "$@"; do
  case "$arg" in
    --target=arm64-apple-macosx*|--target=aarch64-apple-darwin*) target=aarch64-macos ;;
    --target=x86_64-apple-macosx*|--target=x86_64-apple-darwin*) target=x86_64-macos ;;
    -mmacosx-version-min=*) ;;
    *) args+=("$arg") ;;
  esac
done
exec "$ZIG" cc -target "$target" "${args[@]}"
