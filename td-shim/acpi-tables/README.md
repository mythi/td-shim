# Static ACPI tables

The `static-acpi` feature of td-shim embeds the FADT, DSDT and MCFG tables of
this directory instead of relying on the VMM to provide them. They are part of
the td-shim image and therefore measured into MRTD. This takes the platform
description out of the VMM: the image owner decides what the guest sees, for
example for Kata Containers on the QEMU `q35` machine. The tables are small
ASL sources, so a different device model is a matter of editing them and
rebuilding with the standard ACPICA tools (see below).

| Source      | Table | Content                                                      |
|-------------|-------|--------------------------------------------------------------|
| `fadt.asl`  | FACP  | Hardware-reduced FADT, `DSDT` pointer is fixed up by td-shim |
| `dsdt.asl`  | DSDT  | PCIe root bridge (PCI0), MMCONFIG reservation and COM1       |
| `mcfg.asl`  | MCFG  | ECAM window at `0xB0000000`, buses 0-255                     |

The MADT is not included: td-shim builds it from the VMM's MADT, which the VMM
passes in the TD HOB.

## Assumptions

The tables shipped here describe the QEMU `q35` machine and do not describe:

* PCI hotplug, `_PRT` routing (devices must use MSI/MSI-X) or an HPET
* legacy devices other than COM1, there is no VGA window

Adjust the `.asl` files if your VM differs, for example the ECAM base in
`mcfg.asl` and the `_CRS` windows in `dsdt.asl`.

## 64-bit PCI window

Linux assigns all BARs from the DSDT windows (td-shim does not enumerate PCI),
so devices with large BARs, such as confidential GPUs, need a 64-bit window.
By default `build.sh` adds a 1 TiB window at `0x10000000000`. Override it with

```
PCI_MMIO64_BASE=0x20000000000 PCI_MMIO64_SIZE=0x4000000000 ./build.sh
PCI_MMIO64_SIZE=0 ./build.sh    # 32-bit window only
```

The window must not overlap guest RAM or the TD shared-bit address, and must
cover all BARs with natural alignment. QEMU does not enforce it. Each value
changes the DSDT and hence MRTD.

## Regenerating the `.aml` files

The `.aml` files are checked in because td-shim embeds them with
`include_bytes!()`, so a normal build does not need an ASL compiler. After
editing an `.asl` file run, with `iasl` from `acpica-tools` installed:

```
./build.sh
```

Then rebuild td-shim with `--features static-acpi`. The script writes the
`.aml` files next to the sources and is reproducible: running it on unmodified
sources leaves the `.aml` files unchanged.

To inspect an embedded table:

```
iasl -d dsdt.aml
```
