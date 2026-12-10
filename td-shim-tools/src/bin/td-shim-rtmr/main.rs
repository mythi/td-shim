// SPDX-License-Identifier: BSD-2-Clause-Patent

//! Calculate the RTMR[0] and RTMR[1] values of a td-shim Linux boot launched by
//! QEMU (q35) without booting a TD.
//!
//! RTMR[0]: the TD HOB (RAM map, MADT, payload info) and an EV_SEPARATOR.
//! RTMR[1]: an EV_SEPARATOR, the kernel (only if it is not already measured
//! into MRTD) and the kernel command line.

#[macro_use]
extern crate clap;

use std::collections::BTreeMap;
use std::convert::TryInto;
use std::fs;
use std::io::{self, Error, ErrorKind};
use std::path::PathBuf;

use igvm::{IgvmDirectiveHeader, IgvmFile};
use scroll::Pread;
use sha2::{Digest, Sha384};
use td_shim_interface::metadata::*;
use td_shim_tools::td_hob::{build_td_hob, MachineConfig, TdHobParams};

const SIZE_4G: u64 = 1 << 32;
// td-shim images are far smaller than this, it only bounds the IGVM lookup
const MAX_FW_SIZE: u64 = 256 << 20;

const OVMF_TABLE_FOOTER_GUID: [u8; 16] = [
    0xde, 0x82, 0xb5, 0x96, 0xb2, 0x1f, 0xf7, 0x45, 0xba, 0xea, 0xa3, 0x66, 0xc5, 0x5a, 0x08, 0x2d,
];
const OVMF_TABLE_TDX_METADATA_GUID: [u8; 16] = [
    0x35, 0x65, 0x7a, 0xe4, 0x4a, 0x98, 0x98, 0x47, 0x86, 0x5e, 0x46, 0x85, 0xa7, 0xbf, 0x8e, 0xc2,
];
const TDX_METADATA_GUID_SIZE: usize = 16;

fn err<T>(msg: impl Into<String>) -> io::Result<T> {
    Err(Error::new(ErrorKind::InvalidInput, msg.into()))
}

fn sha384(data: &[u8]) -> [u8; 48] {
    Sha384::digest(data).into()
}

fn extend(rtmr: &mut [u8; 48], digest: &[u8; 48]) {
    let mut h = Sha384::new();
    h.update(*rtmr);
    h.update(digest);
    *rtmr = h.finalize().into();
}

fn parse_size(s: &str) -> io::Result<u64> {
    let (num, mul) = match s.chars().last() {
        Some('G') | Some('g') => (&s[..s.len() - 1], 1u64 << 30),
        Some('M') | Some('m') => (&s[..s.len() - 1], 1 << 20),
        Some('K') | Some('k') => (&s[..s.len() - 1], 1 << 10),
        // QEMU's default unit for -m is MiB
        _ => (s, 1 << 20),
    };
    num.parse::<u64>()
        .map(|n| n * mul)
        .or_else(|_| err(format!("bad size '{}'", s)))
}

fn le32(buf: &[u8], off: usize) -> io::Result<u32> {
    buf.get(off..off + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "truncated image"))
}

/// The same lookup as QEMU's `tdvf_get_metadata()` on the firmware image.
fn find_metadata(img: &[u8]) -> io::Result<Vec<TdxMetadataSection>> {
    let size = img.len();
    let bad = || Error::new(ErrorKind::InvalidData, "cannot find the TDX metadata");

    let footer = size.checked_sub(0x30).ok_or_else(bad)?;
    let metadata_off = if img.get(footer..footer + 16) == Some(&OVMF_TABLE_FOOTER_GUID[..]) {
        let total = u16::from_le_bytes(img[footer - 2..footer].try_into().unwrap()) as usize;
        let mut off = footer - 2;
        let mut count = 0usize;
        let end = total.checked_sub(18).ok_or_else(bad)?;
        let mut found = None;
        while count < end {
            let guid = img
                .get(off.checked_sub(16).ok_or_else(bad)?..off)
                .ok_or_else(bad)?;
            let len = u16::from_le_bytes(img[off - 18..off - 16].try_into().unwrap()) as usize;
            if guid == OVMF_TABLE_TDX_METADATA_GUID {
                found = Some(size - le32(img, off - 22)? as usize - TDX_METADATA_GUID_SIZE);
                break;
            }
            if len == 0 {
                return Err(bad());
            }
            off = off.checked_sub(len).ok_or_else(bad)?;
            count += len;
        }
        found.ok_or_else(bad)?
    } else {
        (le32(img, size - TDX_METADATA_OFFSET as usize)? as usize)
            .checked_sub(TDX_METADATA_GUID_SIZE)
            .ok_or_else(bad)?
    };

    let desc_off = metadata_off + TDX_METADATA_GUID_SIZE;
    let desc: TdxMetadataDescriptor = img
        .pread(desc_off)
        .map_err(|_| Error::new(ErrorKind::InvalidData, "truncated metadata"))?;
    if desc.signature != TDX_METADATA_SIGNATURE || desc.version != TDX_METADATA_VERSION {
        return Err(bad());
    }

    let mut off = desc_off + TDX_METADATA_DESCRIPTOR_LEN as usize;
    let mut sections = Vec::new();
    for _ in 0..desc.number_of_section_entry {
        sections.push(
            img.pread::<TdxMetadataSection>(off)
                .map_err(|_| Error::new(ErrorKind::InvalidData, "truncated section table"))?,
        );
        off += TDX_METADATA_SECTION_LEN as usize;
    }
    Ok(sections)
}

/// The TD memory an image provides: the metadata plus, for IGVM files, all
/// the pages it loads (the payload lives there).
struct Image {
    sections: Vec<TdxMetadataSection>,
    pages: Option<BTreeMap<u64, Vec<u8>>>,
    raw: Option<Vec<u8>>,
}

impl Image {
    fn load(path: &PathBuf) -> io::Result<Self> {
        let data = fs::read(path)?;
        if data.get(0..4) != Some(&b"IGVM"[..]) {
            return Ok(Self {
                sections: find_metadata(&data)?,
                pages: None,
                raw: Some(data),
            });
        }

        let igvm = IgvmFile::new_from_binary(&data, None)
            .map_err(|e| Error::new(ErrorKind::InvalidData, format!("bad IGVM file: {e}")))?;
        let mut pages = BTreeMap::new();
        for dir in igvm.directives() {
            if let IgvmDirectiveHeader::PageData {
                gpa, flags, data, ..
            } = dir
            {
                if !flags.shared() {
                    pages.insert(*gpa, data.clone());
                }
            }
        }

        let fw_start = pages
            .range(SIZE_4G - MAX_FW_SIZE..SIZE_4G)
            .next()
            .map(|(gpa, _)| *gpa)
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "no firmware below 4G"))?;
        let mut fw = vec![0u8; (SIZE_4G - fw_start) as usize];
        for (gpa, d) in pages.range(fw_start..SIZE_4G) {
            let o = (gpa - fw_start) as usize;
            fw[o..o + d.len()].copy_from_slice(d);
        }
        Ok(Self {
            sections: find_metadata(&fw)?,
            pages: Some(pages),
            raw: None,
        })
    }

    fn section(&self, ty: u32) -> Option<&TdxMetadataSection> {
        self.sections.iter().find(|s| s.r#type == ty)
    }

    /// Contents of a metadata section as QEMU adds it to the TD.
    fn section_data(&self, s: &TdxMetadataSection) -> Vec<u8> {
        let size = s.memory_data_size as usize;
        match &self.raw {
            Some(raw) => {
                let mut out = vec![0u8; size];
                let (off, len) = (s.data_offset as usize, s.raw_data_size as usize);
                if len != 0 {
                    out[..len].copy_from_slice(&raw[off..off + len]);
                }
                out
            }
            None => self.read_gpa(s.memory_address, s.memory_data_size),
        }
    }

    /// Read memory as loaded by the IGVM file (missing pages are zero).
    fn read_gpa(&self, gpa: u64, len: u64) -> Vec<u8> {
        let mut out = vec![0u8; len as usize];
        if let Some(pages) = &self.pages {
            for (g, d) in pages.range(gpa..gpa + len) {
                let o = (g - gpa) as usize;
                let n = d.len().min(out.len() - o);
                out[o..o + n].copy_from_slice(&d[..n]);
            }
        }
        out
    }
}

/// MRTD as built by QEMU: every metadata section in order, page by page with
/// TDH.MEM.PAGE.ADD, plus TDH.MR.EXTEND for EXTENDMR sections.
fn calc_mrtd(image: &Image, overrides: &[(u32, &[u8])]) -> [u8; 48] {
    let mut h = Sha384::new();
    for sec in &image.sections {
        let data = match overrides.iter().find(|(t, _)| *t == sec.r#type) {
            Some((_, d)) => d.to_vec(),
            None => image.section_data(sec),
        };
        let extend = sec.attributes & TDX_METADATA_ATTRIBUTES_EXTENDMR != 0;
        for page in 0..sec.memory_data_size / 0x1000 {
            let gpa = sec.memory_address + page * 0x1000;
            let mut add = [0u8; 128];
            add[..12].copy_from_slice(b"MEM.PAGE.ADD");
            add[16..24].copy_from_slice(&gpa.to_le_bytes());
            h.update(add);
            if !extend {
                continue;
            }
            for chunk in 0..0x1000 / 0x100 {
                let off = (page * 0x1000 + chunk * 0x100) as usize;
                let mut ext = [0u8; 128];
                ext[..9].copy_from_slice(b"MR.EXTEND");
                ext[16..24].copy_from_slice(&(gpa + chunk * 0x100).to_le_bytes());
                h.update(ext);
                h.update(&data[off..off + 0x100]);
            }
        }
    }
    h.finalize().into()
}

fn main() -> io::Result<()> {
    let m = command!()
        .about("Calculate the RTMR[0]/RTMR[1] of a td-shim Linux boot by QEMU (q35)")
        .arg(arg!(-i --image <FILE> "td-shim IGVM file or raw firmware image").required(true))
        .arg(arg!(-m --mem <SIZE> "QEMU -m, e.g. 2G, 2048M or 2048 (MiB)").required(true))
        .arg(
            arg!(-s --smp <SMP> "QEMU -smp, e.g. cpus=2,maxcpus=4,sockets=4,cores=1,threads=1")
                .required(true),
        )
        .arg(
            arg!(-k --kernel <FILE> "kernel given to QEMU with -kernel (not embedded in the IGVM)"),
        )
        .arg(arg!(-c --cmdline <STRING> "command line given to QEMU with -append, or with igvm-cfg cmdline= for an IGVM with a kernel but no command line"))
        .arg(arg!(--"td-hob-out" <FILE> "write the TD HOB section contents to a file"))
        .get_matches();

    let image = Image::load(&PathBuf::from(m.get_one::<String>("image").unwrap()))?;
    let ram = parse_size(m.get_one::<String>("mem").unwrap())?;
    let machine = MachineConfig::from_args(ram, m.get_one::<String>("smp").unwrap())?;

    let payload = image.section(TDX_METADATA_SECTION_TYPE_PAYLOAD).copied();
    let param = image
        .section(TDX_METADATA_SECTION_TYPE_PAYLOAD_PARAM)
        .copied();
    let (Some(payload), Some(param)) = (payload, param) else {
        return err(
            "the image has no PAYLOAD/PAYLOAD_PARAM sections, only Linux boot is supported",
        );
    };

    let kernel_in_image = payload.raw_data_size != 0;
    let (payload_buf, param_buf);
    if kernel_in_image {
        if m.contains_id("kernel") {
            return err("the image embeds a kernel, do not pass --kernel");
        }
        if image.pages.is_none() {
            return err("an embedded kernel is only supported in IGVM files");
        }
        payload_buf = image.read_gpa(payload.memory_address, payload.memory_data_size);
        if payload_buf[0x202..0x206] != *b"HdrS" {
            return err("the embedded kernel is not a bzImage");
        }
        if param.raw_data_size != 0 {
            if m.contains_id("cmdline") {
                return err("the image embeds a command line, do not pass --cmdline");
            }
            param_buf = image.read_gpa(param.memory_address, param.memory_data_size);
        } else {
            // The VMM fills the IGVM command line parameter area (igvm-cfg cmdline=)
            let cmdline = m.get_one::<String>("cmdline").map_or("", |c| c.as_str());
            if cmdline.len() as u64 >= param.memory_data_size {
                return err("command line too large for the PAYLOAD_PARAM section");
            }
            let mut pb = vec![0u8; param.memory_data_size as usize];
            pb[..cmdline.len()].copy_from_slice(cmdline.as_bytes());
            param_buf = pb;
        }
    } else {
        let (Some(kernel), Some(cmdline)) = (
            m.get_one::<String>("kernel"),
            m.get_one::<String>("cmdline"),
        ) else {
            return err("the image has no kernel, give --kernel and --cmdline");
        };
        let k = fs::read(kernel)?;
        if k.len() as u64 > payload.memory_data_size
            || cmdline.len() as u64 >= param.memory_data_size
        {
            return err("kernel or command line too large for the payload sections");
        }
        let mut kb = vec![0u8; payload.memory_data_size as usize];
        kb[..k.len()].copy_from_slice(&k);
        let mut pb = vec![0u8; param.memory_data_size as usize];
        pb[..cmdline.len()].copy_from_slice(cmdline.as_bytes());
        payload_buf = kb;
        param_buf = pb;
    }

    let hob = build_td_hob(&TdHobParams {
        sections: &image.sections,
        machine: &machine,
        // QEMU emits the HOB only for a -kernel payload, td-shim probes an embedded one
        payload_info: !kernel_in_image,
    })?;
    if let Some(path) = m.get_one::<String>("td-hob-out") {
        fs::write(path, &hob)?;
    }

    let separator = sha384(&0u32.to_le_bytes());

    let mut rtmr0 = [0u8; 48];
    extend(&mut rtmr0, &sha384(&hob));
    extend(&mut rtmr0, &separator);

    let mut rtmr1 = [0u8; 48];
    extend(&mut rtmr1, &separator);
    // td-shim logs the kernel only if the PAYLOAD section is not measured into MRTD
    if payload.attributes == 0 {
        extend(&mut rtmr1, &sha384(&payload_buf));
    }
    extend(&mut rtmr1, &sha384(&param_buf));

    println!(
        "kernel: {}",
        if kernel_in_image {
            "embedded in the IGVM"
        } else {
            "-kernel"
        }
    );
    let mrtd = calc_mrtd(
        &image,
        &[
            (TDX_METADATA_SECTION_TYPE_PAYLOAD, &payload_buf),
            (TDX_METADATA_SECTION_TYPE_PAYLOAD_PARAM, &param_buf),
        ],
    );
    println!("MRTD:  {}", hex::encode(mrtd));
    println!("RTMR0: {}", hex::encode(rtmr0));
    println!("RTMR1: {}", hex::encode(rtmr1));
    Ok(())
}
