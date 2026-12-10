// SPDX-License-Identifier: BSD-2-Clause-Patent

//! Rebuild the TD HOB that QEMU hands to td-shim, so that the RTMR values
//! can be calculated without booting a TD.
//!
//! This mirrors `hw/i386/tdvf-hob.c`, the TDX RAM entry handling in
//! `target/i386/kvm/tdx.c` and the MADT built by `acpi_build_madt()` for the
//! q35 machine. Any deviation from QEMU changes the measurement.

use std::io;

use td_shim_interface::metadata::{
    TdxMetadataSection, TDX_METADATA_SECTION_TYPE_PAYLOAD, TDX_METADATA_SECTION_TYPE_PAYLOAD_PARAM,
    TDX_METADATA_SECTION_TYPE_TD_HOB, TDX_METADATA_SECTION_TYPE_TEMP_MEM,
};

const GIB: u64 = 1 << 30;
const ABOVE_4G_START: u64 = 4 * GIB;

const EFI_HOB_TYPE_HANDOFF: u16 = 0x0001;
const EFI_HOB_TYPE_RESOURCE_DESCRIPTOR: u16 = 0x0003;
const EFI_HOB_TYPE_GUID_EXTENSION: u16 = 0x0004;
const EFI_HOB_TYPE_END_OF_HOB_LIST: u16 = 0xFFFF;
const EFI_HOB_HANDOFF_TABLE_VERSION: u32 = 0x0009;

const EFI_RESOURCE_SYSTEM_MEMORY: u32 = 0x0;
const EFI_RESOURCE_MEMORY_UNACCEPTED: u32 = 0x7;
// PRESENT | INITIALIZED | TESTED, used for both private and unaccepted RAM
const EFI_RESOURCE_ATTRIBUTES: u32 = 0x7;

const HOB_HANDOFF_SIZE: usize = 56;
const HOB_RESOURCE_SIZE: usize = 48;
const HOB_GUID_HEADER_SIZE: usize = 24;
const HOB_END_SIZE: usize = 8;

const TD_ACPI_TABLE_HOB_GUID: [u8; 16] = [
    0x70, 0x58, 0x0c, 0x6a, 0xed, 0xd4, 0xf4, 0x44, 0xa1, 0x35, 0xdd, 0x23, 0x8b, 0x6f, 0x0c, 0x8d,
];
const TD_PAYLOAD_INFO_HOB_GUID: [u8; 16] = [
    0x12, 0xa4, 0x6f, 0xb9, 0x1f, 0x46, 0xe3, 0x4b, 0x8c, 0x0d, 0xad, 0x80, 0x5a, 0x49, 0x7a, 0xc0,
];
const TD_SHIM_PAYLOAD_INFO_TYPE_BZIMAGE: u32 = 1;

const APIC_DEFAULT_ADDRESS: u32 = 0xfee0_0000;
const IO_APIC_DEFAULT_ADDRESS: u32 = 0xfec0_0000;
// ACPI_BUILD_PCI_IRQS: IRQs 5, 9, 10 and 11 get an interrupt source override
const ACPI_BUILD_PCI_IRQS: u32 = (1 << 5) | (1 << 9) | (1 << 10) | (1 << 11);

/// The subset of the QEMU command line that affects the TD HOB (q35 only).
#[derive(Debug, Clone)]
pub struct MachineConfig {
    /// `-m`, in bytes
    pub ram_size: u64,
    /// `-smp cpus=`
    pub cpus: u32,
    /// `-smp maxcpus=`
    pub max_cpus: u32,
    pub dies: u32,
    pub modules: u32,
    pub cores: u32,
    pub threads: u32,
    /// MADT PCAT_COMPAT flag. QEMU turns `pic=auto` into off for TDX.
    pub pic: bool,
}

impl MachineConfig {
    /// Parse `-smp` style `key=value,...` (cpus, maxcpus, sockets, dies,
    /// modules, cores, threads). Missing levels default to 1 and the product
    /// must match maxcpus, because QEMU's own defaulting is not reproduced.
    pub fn from_args(ram_size: u64, smp: &str) -> io::Result<Self> {
        let (mut cpus, mut max_cpus) = (None, None);
        let (mut sockets, mut dies, mut modules, mut cores, mut threads) = (1, 1, 1, 1, 1);

        for (i, item) in smp.split(',').enumerate() {
            let (key, value) = match item.split_once('=') {
                Some(kv) => kv,
                None if i == 0 => ("cpus", item),
                None => return Err(invalid(format!("bad -smp item '{}'", item))),
            };
            let value: u32 = value
                .parse()
                .map_err(|_| invalid(format!("bad -smp value '{}'", item)))?;
            match key {
                "cpus" => cpus = Some(value),
                "maxcpus" => max_cpus = Some(value),
                "sockets" => sockets = value,
                "dies" => dies = value,
                "modules" | "clusters" => modules = value,
                "cores" => cores = value,
                "threads" => threads = value,
                _ => return Err(invalid(format!("unsupported -smp key '{}'", key))),
            }
        }

        let cpus = cpus.ok_or_else(|| invalid("-smp needs cpus".to_string()))?;
        let max_cpus = max_cpus.unwrap_or(cpus);
        if cpus == 0 || cpus > max_cpus {
            return Err(invalid("-smp: need 0 < cpus <= maxcpus".to_string()));
        }
        if sockets * dies * modules * cores * threads != max_cpus {
            return Err(invalid(format!(
                "-smp: sockets*dies*modules*cores*threads must equal maxcpus ({}), \
                 give the topology explicitly",
                max_cpus
            )));
        }

        Ok(Self {
            ram_size,
            cpus,
            max_cpus,
            dies,
            modules,
            cores,
            threads,
            pic: false,
        })
    }

    fn apic_id(&self, idx: u32) -> u32 {
        let width = |count: u32| {
            if count > 1 {
                32 - (count - 1).leading_zeros()
            } else {
                0
            }
        };
        let smt_w = width(self.threads);
        let core_w = width(self.cores);
        let module_w = width(self.modules);
        let die_w = width(self.dies);

        let per_pkg = self.dies * self.modules * self.cores * self.threads;
        let pkg = idx / per_pkg;
        let die = idx / (self.modules * self.cores * self.threads) % self.dies;
        let module = idx / (self.cores * self.threads) % self.modules;
        let core = idx / self.threads % self.cores;
        let smt = idx % self.threads;

        let core_off = smt_w;
        let module_off = core_off + core_w;
        let die_off = module_off + module_w;
        let pkg_off = die_off + die_w;
        (pkg << pkg_off) | (die << die_off) | (module << module_off) | (core << core_off) | smt
    }
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn align8(buf: &mut Vec<u8>) {
    buf.resize(buf.len().next_multiple_of(8), 0);
}

/// The MADT as built by QEMU's `acpi_build_madt()` for q35.
pub fn build_madt(cfg: &MachineConfig) -> Vec<u8> {
    let mut t = Vec::new();
    t.extend_from_slice(b"APIC");
    t.extend_from_slice(&0u32.to_le_bytes()); // length, patched below
    t.push(3); // revision
    t.push(0); // checksum, patched below
    t.extend_from_slice(b"BOCHS ");
    t.extend_from_slice(b"BXPC    ");
    t.extend_from_slice(&1u32.to_le_bytes()); // OEM revision
    t.extend_from_slice(b"BXPC");
    t.extend_from_slice(&1u32.to_le_bytes()); // creator revision

    t.extend_from_slice(&APIC_DEFAULT_ADDRESS.to_le_bytes());
    t.extend_from_slice(&(cfg.pic as u32).to_le_bytes());

    let mut x2apic_mode = false;
    for uid in 0..cfg.max_cpus {
        let apic_id = cfg.apic_id(uid);
        let flags: u32 = if uid < cfg.cpus { 1 } else { 0 };
        if apic_id < 255 {
            t.extend_from_slice(&[0, 8, uid as u8, apic_id as u8]);
            t.extend_from_slice(&flags.to_le_bytes());
        } else {
            t.extend_from_slice(&[9, 16, 0, 0]);
            t.extend_from_slice(&apic_id.to_le_bytes());
            t.extend_from_slice(&flags.to_le_bytes());
            t.extend_from_slice(&uid.to_le_bytes());
        }
        if apic_id > 254 {
            x2apic_mode = true;
        }
    }

    // I/O APIC, id 0
    t.extend_from_slice(&[1, 12, 0, 0]);
    t.extend_from_slice(&IO_APIC_DEFAULT_ADDRESS.to_le_bytes());
    t.extend_from_slice(&0u32.to_le_bytes());

    let xrupt = |t: &mut Vec<u8>, src: u8, gsi: u32, flags: u16| {
        t.extend_from_slice(&[2, 10, 0, src]);
        t.extend_from_slice(&gsi.to_le_bytes());
        t.extend_from_slice(&flags.to_le_bytes());
    };
    xrupt(&mut t, 0, 2, 0);
    for irq in 1..16u32 {
        if ACPI_BUILD_PCI_IRQS & (1 << irq) != 0 {
            xrupt(&mut t, irq as u8, irq, 0xd);
        }
    }

    if x2apic_mode {
        t.extend_from_slice(&[0xa, 12, 0, 0, 0, 0]);
        t.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        t.extend_from_slice(&[1, 0, 0, 0]);
    } else {
        t.extend_from_slice(&[4, 6, 0xff, 0, 0, 1]);
    }

    let len = t.len() as u32;
    t[4..8].copy_from_slice(&len.to_le_bytes());
    let sum = t.iter().fold(0u8, |a, b| a.wrapping_add(*b));
    t[9] = 0u8.wrapping_sub(sum);
    t
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum RamType {
    Unaccepted,
    Added,
}

struct RamEntry {
    address: u64,
    length: u64,
    ty: RamType,
}

fn initial_ram_entries(cfg: &MachineConfig) -> Vec<RamEntry> {
    // pc_q35_init(): the RAM below 4G is 2G for big guests, 2.75G otherwise
    let lowmem: u64 = if cfg.ram_size >= 0xb000_0000 {
        0x8000_0000
    } else {
        0xb000_0000
    };
    let (below, above) = if cfg.ram_size >= lowmem {
        (lowmem, cfg.ram_size - lowmem)
    } else {
        (cfg.ram_size, 0)
    };

    let mut v = vec![RamEntry {
        address: 0,
        length: below,
        ty: RamType::Unaccepted,
    }];
    if above > 0 {
        v.push(RamEntry {
            address: ABOVE_4G_START,
            length: above,
            ty: RamType::Unaccepted,
        });
    }
    v
}

/// `tdx_accept_ram_range()`
fn accept_ram_range(entries: &mut Vec<RamEntry>, address: u64, length: u64) -> io::Result<()> {
    let e = entries
        .iter_mut()
        .find(|e| !(address + length <= e.address || address >= e.address + e.length))
        .ok_or_else(|| invalid(format!("section at 0x{:x} is outside of RAM", address)))?;

    if e.address > address || e.address + e.length < address + length {
        return Err(invalid(format!(
            "section at 0x{:x} is not contained by one RAM entry",
            address
        )));
    }
    if e.ty == RamType::Added {
        return Ok(());
    }

    let (old_start, old_len) = (e.address, e.length);
    e.address = address;
    e.length = length;
    e.ty = RamType::Added;

    let mut extra = Vec::new();
    if address > old_start {
        extra.push(RamEntry {
            address: old_start,
            length: address - old_start,
            ty: RamType::Unaccepted,
        });
    }
    let tail = address + length;
    if tail < old_start + old_len {
        extra.push(RamEntry {
            address: tail,
            length: old_start + old_len - tail,
            ty: RamType::Unaccepted,
        });
    }
    entries.extend(extra);
    Ok(())
}

pub struct TdHobParams<'a> {
    pub sections: &'a [TdxMetadataSection],
    pub machine: &'a MachineConfig,
    /// Emit the payload information HOB (a bzImage is always reported)
    pub payload_info: bool,
}

/// Build the HOB list up to EfiEndOfHobList, which is what td-shim measures.
pub fn build_td_hob(p: &TdHobParams) -> io::Result<Vec<u8>> {
    let hob_section = p
        .sections
        .iter()
        .find(|s| s.r#type == TDX_METADATA_SECTION_TYPE_TD_HOB)
        .ok_or_else(|| invalid("no TD_HOB section in the metadata".to_string()))?;

    let mut ram = initial_ram_entries(p.machine);
    for s in p.sections.iter().filter(|s| {
        matches!(
            s.r#type,
            TDX_METADATA_SECTION_TYPE_TD_HOB
                | TDX_METADATA_SECTION_TYPE_TEMP_MEM
                | TDX_METADATA_SECTION_TYPE_PAYLOAD
                | TDX_METADATA_SECTION_TYPE_PAYLOAD_PARAM
        )
    }) {
        accept_ram_range(&mut ram, s.memory_address, s.memory_data_size)?;
    }
    ram.sort_by_key(|e| e.address);

    let mut hob: Vec<u8> = Vec::new();

    // Handoff HOB; EfiEndOfHobList is patched below
    hob.extend_from_slice(&EFI_HOB_TYPE_HANDOFF.to_le_bytes());
    hob.extend_from_slice(&(HOB_HANDOFF_SIZE as u16).to_le_bytes());
    hob.extend_from_slice(&0u32.to_le_bytes());
    hob.extend_from_slice(&EFI_HOB_HANDOFF_TABLE_VERSION.to_le_bytes());
    hob.extend_from_slice(&0u32.to_le_bytes()); // BootMode
    hob.extend_from_slice(&[0u8; 32]); // EfiMemory{Top,Bottom}, EfiFreeMemory{Top,Bottom}
    hob.extend_from_slice(&0u64.to_le_bytes()); // EfiEndOfHobList
    debug_assert_eq!(hob.len(), HOB_HANDOFF_SIZE);

    for e in &ram {
        let resource_type = match e.ty {
            RamType::Unaccepted => EFI_RESOURCE_MEMORY_UNACCEPTED,
            RamType::Added => EFI_RESOURCE_SYSTEM_MEMORY,
        };
        hob.extend_from_slice(&EFI_HOB_TYPE_RESOURCE_DESCRIPTOR.to_le_bytes());
        hob.extend_from_slice(&(HOB_RESOURCE_SIZE as u16).to_le_bytes());
        hob.extend_from_slice(&0u32.to_le_bytes());
        hob.extend_from_slice(&[0u8; 16]); // Owner
        hob.extend_from_slice(&resource_type.to_le_bytes());
        hob.extend_from_slice(&EFI_RESOURCE_ATTRIBUTES.to_le_bytes());
        hob.extend_from_slice(&e.address.to_le_bytes());
        hob.extend_from_slice(&e.length.to_le_bytes());
    }

    let add_guid_hob = |hob: &mut Vec<u8>, guid: &[u8; 16], data: &[u8]| -> io::Result<()> {
        let size = HOB_GUID_HEADER_SIZE + data.len();
        if size > u16::MAX as usize {
            return Err(invalid("GUID HOB too large".to_string()));
        }
        hob.extend_from_slice(&EFI_HOB_TYPE_GUID_EXTENSION.to_le_bytes());
        hob.extend_from_slice(&(size as u16).to_le_bytes());
        hob.extend_from_slice(&0u32.to_le_bytes());
        hob.extend_from_slice(guid);
        hob.extend_from_slice(data);
        align8(hob);
        Ok(())
    };

    add_guid_hob(&mut hob, &TD_ACPI_TABLE_HOB_GUID, &build_madt(p.machine))?;

    if p.payload_info {
        let mut info = Vec::new();
        info.extend_from_slice(&TD_SHIM_PAYLOAD_INFO_TYPE_BZIMAGE.to_le_bytes());
        info.extend_from_slice(&0u32.to_le_bytes());
        info.extend_from_slice(&0u64.to_le_bytes()); // entry_point
        add_guid_hob(&mut hob, &TD_PAYLOAD_INFO_HOB_GUID, &info)?;
    }

    hob.extend_from_slice(&EFI_HOB_TYPE_END_OF_HOB_LIST.to_le_bytes());
    hob.extend_from_slice(&(HOB_END_SIZE as u16).to_le_bytes());
    hob.extend_from_slice(&0u32.to_le_bytes());
    align8(&mut hob);

    // QEMU records the address following the end-of-list HOB
    let end = hob_section.memory_address + hob.len() as u64;
    hob[48..56].copy_from_slice(&end.to_le_bytes());

    if hob.len() as u64 > hob_section.memory_data_size {
        return Err(invalid(
            "TD HOB does not fit into the TD_HOB section".to_string(),
        ));
    }
    Ok(hob)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::TryInto;

    #[test]
    fn apic_ids_sockets_only() {
        let c = MachineConfig::from_args(1 << 30, "cpus=2,maxcpus=4,sockets=4").unwrap();
        assert_eq!(
            (0..4).map(|i| c.apic_id(i)).collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
    }

    #[test]
    fn apic_ids_gaps() {
        // 3 cores per socket need 2 bits, so socket 1 starts at APIC ID 4
        let c = MachineConfig::from_args(1 << 30, "cpus=6,sockets=2,cores=3").unwrap();
        assert_eq!(
            (0..6).map(|i| c.apic_id(i)).collect::<Vec<_>>(),
            [0, 1, 2, 4, 5, 6]
        );
    }

    #[test]
    fn madt_checksum_and_length() {
        let c = MachineConfig::from_args(1 << 30, "cpus=2,maxcpus=4,sockets=4").unwrap();
        let t = build_madt(&c);
        assert_eq!(
            u32::from_le_bytes(t[4..8].try_into().unwrap()) as usize,
            t.len()
        );
        assert_eq!(t.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
    }
}
