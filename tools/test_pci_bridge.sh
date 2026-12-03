#!/bin/sh
set -eu
TASK_ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$TASK_ROOT"
TASK_OUT="$TASK_ROOT/target/pci-bridge"
mkdir -p "$TASK_OUT"
if [ -z "${RUSTC:-}" ]; then
    if RUSTC=$(command -v rustc 2>/dev/null); then
        :
    elif [ -n "${CARGO_HOME:-}" ] && [ -x "$CARGO_HOME/bin/rustc" ]; then
        RUSTC="$CARGO_HOME/bin/rustc"
    else
        RUSTC="$HOME/.cargo/bin/rustc"
    fi
fi
cc -std=c11 -Wall -Wextra -Werror -I src/nvidia/kernel src/nvidia/kernel/pci-fixtures.c -o "$TASK_OUT/c-fixture"
"$TASK_OUT/c-fixture"
cc -std=c11 -Wall -Wextra -Werror -I src/nvidia/kernel tests/pci-mock/no_aperture_fixture.c -o "$TASK_OUT/no-aperture-fixture"
"$TASK_OUT/no-aperture-fixture"
cc -std=c11 -Wall -Wextra -Werror -DNV_RS_HAVE_VIDEO_IS_PRIMARY_DEVICE -DCONFIG_VIDEO=1 -I src/nvidia/kernel tests/pci-mock/rebar_fixture.c -o "$TASK_OUT/rebar-fixture-video"
"$TASK_OUT/rebar-fixture-video"
cc -std=c11 -Wall -Wextra -Werror -DNV_RS_HAVE_VIDEO_IS_PRIMARY_DEVICE -I src/nvidia/kernel tests/pci-mock/rebar_fixture.c -o "$TASK_OUT/rebar-fixture-vga"
"$TASK_OUT/rebar-fixture-vga"
cc -std=c11 -Wall -Wextra -Werror -I src/nvidia/kernel -fPIE -c tests/pci-mock/ffi.c -o "$TASK_OUT/c-adapter.o"
"$RUSTC" --edition=2024 --crate-name nv_rs_abi --crate-type=rlib src/common/abi/src/lib.rs -o "$TASK_OUT/libnv_rs_abi.rlib"
"$RUSTC" --edition=2024 --crate-name nv_rs_core --crate-type=rlib src/nvidia/src/lib.rs --extern nv_rs_abi="$TASK_OUT/libnv_rs_abi.rlib" -o "$TASK_OUT/libnv_rs_core.rlib"
"$RUSTC" --edition=2024 --test --crate-name nv_pci_bridge tests/pci-mock/ffi.rs --extern nv_rs_core="$TASK_OUT/libnv_rs_core.rlib" --extern nv_rs_abi="$TASK_OUT/libnv_rs_abi.rlib" -L dependency="$TASK_OUT" -C link-arg="$TASK_OUT/c-adapter.o" -o "$TASK_OUT/rust-fixture"
"$TASK_OUT/rust-fixture"
