#!/bin/sh
# Builds and runs the tests with no C compiler, assembler or system linker in
# reach: PATH holds cargo, rustc and the three shell tools the linker wrapper
# needs, and the test program is linked by the `rust-lld` that comes with Rust.
# (There is no build script in the workspace.) x86_64 Linux.
#
# What is still used of the system are the C library's start files and link
# stubs, which every Rust program on this target needs.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
sysroot=$(rustc --print sysroot)
box=$(mktemp -d)
rm=$(command -v rm)
trap '"$rm" -rf "$box"' EXIT
crt=$(dirname "$(find /usr/lib /usr/lib64 -name Scrt1.o 2>/dev/null | head -1)")
gcc=$(dirname "$(find /usr/lib/gcc -name crtbeginS.o | grep -v /32/ | head -1)")

mkdir "$box/bin"
for tool in sh sed grep; do ln -s "$(command -v $tool)" "$box/bin/$tool"; done
# rustc calls a program named `ld.lld` with a linker's command line, not a C
# compiler's. The wrapper adds what a C compiler would have.
cat > "$box/bin/ld.lld" <<WRAP
#!/bin/sh
exec "$sysroot/lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld" -flavor gnu \\
  -dynamic-linker /lib64/ld-linux-x86-64.so.2 -L"$crt" -L"$gcc" -L/usr/lib \\
  "$crt/Scrt1.o" "$crt/crti.o" "$gcc/crtbeginS.o" "\$@" "$gcc/crtendS.o" "$crt/crtn.o"
WRAP
chmod +x "$box/bin/ld.lld"

export PATH="$sysroot/bin:$box/bin"
found=0
for p in cc gcc g++ c++ clang cpp tcc as gas ld ld.bfd ld.gold nasm yasm make cmake perl; do
  if command -v "$p"; then found=1; fi
done
[ "$found" = 0 ] || { echo "a C toolchain is on PATH: this would prove nothing"; exit 1; }
echo "no C compiler, assembler or system linker on PATH"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$box/bin/ld.lld"
export CARGO_TARGET_DIR="$box/target"
cargo test --release --manifest-path "$here/Cargo.toml" --lib -- --skip soak --skip every_length
echo "NO C TOOLCHAIN: OK"
