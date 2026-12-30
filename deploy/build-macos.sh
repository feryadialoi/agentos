#!/usr/bin/env bash
# Builds the release binary for Macs with Apple silicon on Linux, with zig as compiler and linker.
# Needs cargo-zigbuild, zig and the Rust target aarch64-apple-darwin. No Apple SDK.
#
# Usage: AGENTOS_VERSION=0.1.45 bash deploy/build-macos.sh
#
# zig brings the C headers and libSystem of macOS, but not Apple's frameworks. macos-stubs/ holds
# the names the program uses from them. When a new dependency uses another one, the linker stops
# with "undefined symbol: _Name": add that name to the file of its framework.
set -euo pipefail

cd "$(dirname "$0")/.."

# The oldest macOS the program starts on. Without it zig takes the one it prefers (15.0).
export MACOSX_DEPLOYMENT_TARGET=11.0
export CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS="-L framework=$PWD/deploy/macos-stubs"

cargo zigbuild --release --locked -p agentos-cli --target aarch64-apple-darwin

# Linux cannot start the program, so read from its header what it asks of a Mac.
python3 - "${CARGO_TARGET_DIR:-target}/aarch64-apple-darwin/release/agentos" "$MACOSX_DEPLOYMENT_TARGET" <<'EOF'
import struct
import sys

BUILD_VERSION, CODE_SIGNATURE = 0x32, 0x1D

path, wanted = sys.argv[1:]
with open(path, "rb") as program:
    data = program.read()
magic, cpu = struct.unpack_from("<II", data, 0)
if (magic, cpu) != (0xFEEDFACF, 0x0100000C):
    sys.exit(f"{path} is not a program for Apple silicon")
offset, oldest, signed = 32, None, False
for _ in range(struct.unpack_from("<I", data, 16)[0]):
    command, size = struct.unpack_from("<II", data, offset)
    if command == BUILD_VERSION:
        version = struct.unpack_from("<I", data, offset + 12)[0]
        oldest = f"{version >> 16}.{version >> 8 & 255}"
    signed = signed or command == CODE_SIGNATURE
    offset += size
if oldest != wanted:
    sys.exit(f"{path} needs macOS {oldest}, not {wanted}")
if not signed:
    sys.exit(f"{path} is not signed, so a Mac refuses to start it")
print(f"{path}: Apple silicon, macOS {oldest} or newer, signed")
EOF
