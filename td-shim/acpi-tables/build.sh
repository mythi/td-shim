#!/bin/bash
# Regenerate the static ACPI tables embedded by the `static-acpi` feature.
# Requires iasl from acpica-tools.
#
# The 64-bit PCI window in dsdt.asl is configurable. It must not overlap guest
# RAM or the TD shared-bit address. The guest OS places the BARs, so it must be
# large enough for all of them (naturally aligned).
#   PCI_MMIO64_BASE  default 0x10000000000 (1 TiB)
#   PCI_MMIO64_SIZE  default 0x10000000000 (1 TiB), 0 = no 64-bit window
# Every distinct value yields a different measurement (MRTD).
set -e
cd "$(dirname "$0")"
base=${PCI_MMIO64_BASE:-0x10000000000}
size=${PCI_MMIO64_SIZE:-0x10000000000}
tmp=$(mktemp -d)
: > "$tmp/pci_mmio64.h"
if [ $((size)) -ne 0 ]; then
    printf '#define PCI_MMIO64_BASE 0x%x\n#define PCI_MMIO64_SIZE 0x%x\n#define PCI_MMIO64_MAX 0x%x\n' \
        $((base)) $((size)) $((base + size - 1)) > "$tmp/pci_mmio64.h"
fi
for t in dsdt fadt mcfg; do
    iasl -p "$tmp/$t" -I "$tmp" -tc "$t.asl"
    cp "$tmp/$t.aml" .
done
rm -rf "$tmp"
