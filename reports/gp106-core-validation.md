# GP106 core validation

This branch covers GP106 physical-function metadata, framebuffer placement,
BAR2, WPR image construction, and SEC2 core operations. The reference for the
instruction comparisons is NVIDIA Linux 580.178.04. The checks execute the
original instructions in Unicorn with modeled register and service inputs.
The Rust tests compare the corresponding results, operation ordering and
failure paths against the generated fixtures.

## Reproduction

Use the project's Rust toolchain and a Python interpreter with Unicorn and
pyelftools. Extract the original driver package separately and use
`target/reference-580.178.04/kernel/nvidia/nv-kernel.o_binary` or set
`NV_RS_ORIGINAL` to the original object. Set `REA_PYTHON` if the Python
dependencies are installed in a separate environment.

Run a single area with `bash tools/gp106/check.sh <area>`. Run the full GP106
offline set from the repository root with:

```sh
bash tools/gp106/check.sh all
```

`all` runs the areas `memory legacy layout regions heap-inputs acr wpr sec2
hs-wpr upload launch run unmap control inputs tlb pf-cpu pte-policy bar2` in
that order and stops at the first failure. It exits 2 without running anything
when the interpreter cannot import Unicorn and pyelftools or the original
object is not found. `tools/validate_all.sh` runs it as the `gp106_oracles`
step and reports that exit status as SKIP.

The checks generate fixtures and firmware-derived data under `target/`. JSON
summaries from the original-instruction checks are under
`target/gp106-reports/`. The PF CPU check compares generated metadata with
the tracked Rust file before compiling. To regenerate the tracked metadata
explicitly, run `target/rea-python/bin/python tools/gp106/pf_cpu.py --write`.

## Validation results

The GP106 core change was validated on Fedora's Linux `7.3.4-300.fc45.x86_64`,
Rust `1.100.0` and Unicorn `2.1.2`.

| Validation | Result |
| --- | --- |
| Rust workspace | 1,034 passed, 150 opt-in tests ignored |
| GP106 offline groups [E] | 18/18 groups, 87 Rust tests passed, including all 26 GP106 opt-in comparisons |
| GP106 placement and BAR2 [E] | 1,296 placement cases and 113 BAR2 cases. BAR2 replay matched 97 complete traces and 16 stopping prefixes over 1,122,188 accesses |
| Shared GV100 placement oracle [E] | 11,427 original-instruction cases compared successfully |
| Kernel Rust object | 14/14 static checks passed, IBT enforced, 222 data relocations to code, 1,000-byte maximum stack frame |
| Production kernel module | 18/18 module checks passed, IBT enforced, 0 unsupported GOT relocations, 1,000-byte maximum stack frame |
| QEMU/KVM EDU | Both normal and IOMMU configurations passed, with two validated guest results each |
| Project validation | All 32 offline stages listed in `tools/validate_all.sh` passed when run individually |

The Fedora host fixtures used position-independent C objects for Rust PIE
linking. The EDU fixture used Fedora's IBT, call padding, retpoline, return
thunk and SLS flags. The live validation stage remains pending.

The chip selection regression passed 12 BAR2 tests, including comparisons
against 113 GP106 and 175 GV100 original-instruction cases. It also passed
five GPU architecture and physical-function constructor tests, the constructor
code-generation audit, and all 18 production module checks.

## SEC2 failure behavior

The native halt wait `_nv028782rm+0x49` replaces the saved timer status after
each poll. With CPUCTL reads `0, 0, 0x10` and timer statuses `7, 0`, the
original returns OK and `_nv028781rm` retires the mapping and VM resources.
The control oracle replays this sequence. A nonzero final status retains the
resources.

The mapped runner preserves the original create and map status exits, which
leave the DMA-index interrupt mask cleared. A Rust provider error after the
mask has been saved triggers restoration. The runner's teardown retry
resumes from the retained resource state and restores the mask after the retry.

## GP106 ACR first-open

Generate the GP106 pack from a local 580.178.04 object.

```sh
python3 tools/extract_gv100_firmware.py --family gp106-acr \
    --rm-object target/reference-580.178.04/kernel/nvidia/nv-kernel.o_binary
```

The extractor writes `target/firmware/nvidia-rs/580.178.04/gp106-acr.fw`.
The kernel requests `nvidia-rs/580.178.04/gp106-acr.fw` from the Linux firmware
loader. The pack contains 14 records for the HS image, SEC2 bootstrap loader,
and PMU and SEC2 LS images. The loader checks the source and record metadata
before allocation. Falcon hardware authenticates the firmware payload.

The runtime uploads the prepared WPR, HS image and SEC2 page tables through
PRAMIN, programs the system-memory flush page and commits the GP106 BAR2
aperture. SEC2 publishes the image mapping, binds the VID instance, loads the
bootstrap, starts the CPU and waits for halt. Acceptance requires
`MAILBOX0 == 0`, matching region 1 bounds and write mask, and an empty
region 2. The GP106 first-open uses the configured RM thread timeout owner.

First-open returns the original stage error if cleanup also fails. The owner
keeps resources reachable by hardware until SEC2 has stopped and framebuffer
flushes have drained. It tears down BAR2, clears the temporary flush address
and releases the DMA backing. A later attempt can finish pending cleanup.
Once SEC2 has been submitted, the owner records its result and prevents
resubmission. Successful certification is published after cleanup.

`sh tools/gp106/test_runtime.sh` exercises the complete transaction with
modeled registers and the Linux DMA bridge fixture. The scope is an already
posted physical function admitted by the existing VRAM probe. NVDEC VPR
scrubbing and on-device execution are outside this validation.

| Step 1 offline validation | Result |
| --- | --- |
| Cargo fmt, Rustfmt on touched files, Clippy with warnings denied | Passed |
| Cargo workspace tests | 1,337 passed, 150 opt-in tests ignored |
| GP106 runtime and flush fixtures | 18 and 5 tests passed |
| Timeout runtime and device software fixtures | 14 tests each, including two additional timeout compile-fail checks |
| PCI bridge | 235 C fixture checks and 1 Rust test passed |
| 580.178.04 original-instruction replay [E] | GP106 ACR pack and loader, BAR2, SEC2 runner, SEC2 inputs, TLB and WPR reader passed |
| Module build and checker | 18/18 checks with IBT enforced, 304 resolved code targets, `largest_stack` 1,016 bytes |
| Rust kernel object relocations | Zero GOT, `memcpy`, `memset` or `memmove` |
| Kernel module gate fixtures | 12 tests, 28 cases passed with IBT enforced |

## Evidence boundary

GP106 core tests exercise modeled services. The generic QEMU EDU tests exercise
the Linux PCI and DMA adapters. GP106 first-open, firmware execution on the
device, and workload parity against the stock driver require a separate
physical-device baseline and replay.
