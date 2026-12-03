#!/bin/sh
# Compile the production GP106 owner and bring-up runtime. Unexpected OS calls abort.
set -eu
cd "$(dirname "$0")/../.."
export CCACHE_DIR="${CCACHE_DIR:-$PWD/target/ccache}"
task_out=target/gp106-runtime
mkdir -p "$task_out"
task_rustc=${RUSTC:-rustc}
# Reuse the offline extractor's artifacts only when all fixture inputs exist.
if [ ! -s target/firmware/nvidia-rs/580.178.04/gp106-acr.fw ] ||
   [ ! -s target/gp106-acr/image-1.bin ] ||
   [ ! -s target/gp106-acr/loader-code.bin ]; then
    "${REA_PYTHON:-python3}" tools/gp106/acr_firmware.py
fi
python3 - "$task_out/unexpected.c" <<'PY'
from pathlib import Path
import re, sys
paths = ['src/nvidia/kernel/dma.rs']
names = set()
for path in paths:
    names.update(re.findall(r'^\s+fn (nv_rs_\w+)\(', Path(path).read_text(), re.M))
output = '#include <stdio.h>\n#include <stdlib.h>\n'
for name in sorted(names):
    output += f'_Noreturn void {name}(void) {{ fputs("unexpected {name}\\n", stderr); abort(); }}\n'
Path(sys.argv[1]).write_text(output)
PY
cc -std=c11 -Wall -Wextra -Werror -c "$task_out/unexpected.c" -o "$task_out/unexpected.o"
"$task_rustc" --edition=2024 --crate-name nv_rs_abi --crate-type=rlib \
    src/common/abi/src/lib.rs -o "$task_out/libnv_rs_abi.rlib"
"$task_rustc" --edition=2024 -C opt-level=2 --crate-name nv_rs_core --crate-type=rlib \
    src/nvidia/src/lib.rs --extern nv_rs_abi="$task_out/libnv_rs_abi.rlib" \
    -o "$task_out/libnv_rs_core.rlib"
"$task_rustc" --edition=2024 -C opt-level=2 --test tests/gp106-runtime/fixture.rs \
    --extern nv_rs_abi="$task_out/libnv_rs_abi.rlib" \
    --extern nv_rs_core="$task_out/libnv_rs_core.rlib" -L dependency="$task_out" \
    -C relocation-model=static -C link-arg="$task_out/unexpected.o" \
    -o "$task_out/runtime-test"
"$task_out/runtime-test" --test-threads=1
