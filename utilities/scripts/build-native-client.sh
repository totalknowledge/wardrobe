#!/usr/bin/env bash
set -euo pipefail

export LC_ALL=C
REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$REPO_ROOT"

target=$(rustc -vV | sed -n 's/^host: //p')
if [[ $(uname -s) != Linux || "$target" != *-unknown-linux-gnu ]]; then
    printf 'The native client distribution requires a Linux GNU build host.\n' >&2
    exit 1
fi

dist_dir="$REPO_ROOT/target/dist"
mkdir -p "$dist_dir"
work=$(mktemp -d /tmp/wardrobe-client.XXXXXX)
trap 'rm -rf "$work"; rm -f "${pending_archive:-}"' EXIT
stage="$work/package"
mkdir -p "$stage/include" "$stage/lib" "$stage/licenses/rust-std" "$work/consumer"

cargo metadata --locked --format-version 1 --filter-platform "$target" > "$work/metadata.json"
target_dir=$(python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])' < "$work/metadata.json")
version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' bindings/c/Cargo.toml)
archive_name="wardrobe-client_${version}_$(dpkg --print-architecture).tar.gz"

cargo rustc --locked --color never --release --package wardrobe-c --target "$target" -- \
    --print native-static-libs -C link-arg=-Wl,-soname,libwardrobe-client.so 2>&1 | tee "$work/build.log"
install -m 644 bindings/c/include/wardrobe-client.h "$stage/include/"
install -m 755 "$target_dir/$target/release/libwardrobe_c.so" "$stage/lib/libwardrobe-client.so"
install -m 644 "$target_dir/$target/release/libwardrobe_c.a" "$stage/lib/libwardrobe-client.a"
install -m 644 bindings/c/LICENSE "$stage/LICENSE"

cargo tree --locked --package wardrobe-c --target "$target" --edges normal,no-proc-macro \
    --prefix none --format '{p}' > "$work/dependencies"
python3 - "$work/metadata.json" "$work/dependencies" "$stage" <<'PY'
import json
from pathlib import Path
import re
import shutil
import sys

metadata, dependencies, stage = map(Path, sys.argv[1:])
packages = json.loads(metadata.read_text())["packages"]
runtime = {tuple(line.split()[:2]) for line in dependencies.read_text().splitlines()}
for package in packages:
    name, version = package["name"], package["version"]
    if (name, f"v{version}") not in runtime:
        continue
    root = Path(package["manifest_path"]).parent
    if package["source"] is None and (root / "LICENSE").read_bytes() == (stage / "LICENSE").read_bytes():
        continue
    texts = {path for path in root.rglob("*") if path.is_file() and
             re.match(r"^(LICENSE|UNLICENSE|COPYING|COPYRIGHT|NOTICE|PATENTS)(?:[._-]|$)", path.name, re.I)}
    if package["license_file"]:
        texts.add(root / package["license_file"])
    if not texts:
        sys.exit(f"Missing license text for {name} {version}")
    for path in sorted(texts):
        destination = stage / "licenses" / f"{name}-{version}" / path.relative_to(root)
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, destination)
PY

rust_docs="$(rustc --print sysroot)/share/doc/rust"
if [[ ! -f "$rust_docs/COPYRIGHT-library.html" ]]; then
    printf 'Install the toolchain notices with rustup component add rust-docs.\n' >&2
    exit 1
fi
cp "$rust_docs/COPYRIGHT-library.html" "$stage/licenses/rust-std/"
cp -R "$rust_docs/licenses" "$stage/licenses/rust-std/"

shared="$stage/lib/libwardrobe-client.so"
glibc_version=$(readelf -V "$shared" | grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' | sort -Vu | tail -n 1)
static_flags=$(sed -n 's/^note: native-static-libs: //p' "$work/build.log" | tail -n 1)
test -n "$static_flags"
{
    printf 'Wardrobe Client %s (%s)\n' "$version" "$target"
    printf 'Shared library glibc symbol requirement: %s\n' "${glibc_version#GLIBC_}"
    readelf -d "$shared" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/Runtime dependency: \1/p'
    printf 'Build host libc: %s\n' "$(getconf GNU_LIBC_VERSION)"
    printf 'Compiler-reported static link flags: %s\n' "$static_flags"
} > "$stage/BUILD-INFO"

pending_archive=$(mktemp "$dist_dir/.$archive_name.XXXXXX")
tar -czf "$pending_archive" -C "$stage" include lib LICENSE licenses BUILD-INFO

cp samples/c-abi/client.c "$work/consumer/"
tar -xzf "$pending_archive" -C "$work/consumer"
cd "$work/consumer"

grep -E '^[[:alpha:]].*wardrobe_cabi_[a-z_]+\(' include/wardrobe-client.h |
    grep -oE 'wardrobe_cabi_[a-z_]+' | sort > "$work/header-symbols"
nm -D --defined-only --format=posix lib/libwardrobe-client.so |
    awk '{print $1}' | sort > "$work/shared-symbols"
nm -g --defined-only --format=posix lib/libwardrobe-client.a 2> "$work/nm.log" |
    awk '$1 ~ /^wardrobe_cabi_/ {print $1}' | sort > "$work/static-symbols"
diff -u "$work/header-symbols" "$work/shared-symbols"
diff -u "$work/header-symbols" "$work/static-symbols"
readelf -d lib/libwardrobe-client.so | grep -F '(SONAME)' | grep -F '[libwardrobe-client.so]'

cc -std=c11 -Wall -Wextra -Werror -pedantic -Iinclude client.c \
    -Llib -lwardrobe-client -Wl,-rpath,'$ORIGIN/lib' -o client-shared
cc -std=c11 -Wall -Wextra -Werror -pedantic -Iinclude client.c \
    lib/libwardrobe-client.a -lm -lrt -pthread -lgcc_s -lutil -ldl -o client-static
c++ -std=c++11 -Wall -Wextra -Werror -pedantic -Iinclude -x c++ -c client.c -o client-cpp.o
c++ client-cpp.o -Llib -lwardrobe-client -Wl,-rpath,'$ORIGIN/lib' -o client-cpp
readelf -d client-shared > "$work/shared-dependencies"
readelf -d client-static > "$work/static-dependencies"
grep -F '[libwardrobe-client.so]' "$work/shared-dependencies"
if grep -Fq 'libwardrobe' "$work/static-dependencies"; then
    printf 'Static consumer unexpectedly links a Wardrobe shared library.\n' >&2
    exit 1
fi

unset LD_LIBRARY_PATH LD_PRELOAD
for client in client-shared client-static; do
    printf 'Testing %s from the extracted package\n' "$client"
    db="$client-db"
    mkdir "$db"
    if "./$client" read "$db" > "$work/open-error" 2>&1; then
        printf 'ReadOnly unexpectedly opened uninitialized storage.\n' >&2
        exit 1
    fi
    grep -F 'Wardrobe initialization failed: {"error":' "$work/open-error"
    "./$client" write "$db"
    before=$(tar --sort=name -cf - "$db" | sha256sum)
    "./$client" read "$db"
    after=$(tar --sort=name -cf - "$db" | sha256sum)
    test "$before" = "$after"
done
./client-cpp read client-shared-db

chmod 644 "$pending_archive"
mv -f "$pending_archive" "$dist_dir/$archive_name"
printf 'Validated native client archive: %s\n' "$dist_dir/$archive_name"
