//! What this system has that a cartridge's build asks for: its platform and,
//! on Linux, its glibc.
//!
//! A Linux program asks for the glibc it was linked against. Its dynamic loader
//! refuses to start it on a system whose glibc is older than the newest version
//! it names, printing `version 'GLIBC_2.43' not found` for each name. A host
//! finds that out without starting anything, twice: before it downloads a
//! build, from what the registry records of it
//! ([`crate::bifaci::cartridge_repo::CartridgeBuild::glibc`]), and before it
//! starts an installed cartridge, from the cartridge's own files
//! ([`HostSystem::refuses`]). Whether a system runs a build is one decision, the
//! proved model's (`CapDAG.Registry.Runs.runs`).

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::formal::registry::runs as model;

/// A glibc release: `2.35`, or `2.2.5` for the three-part names of its early
/// versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlibcVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl GlibcVersion {
    pub fn new(major: u32, minor: u32) -> Self {
        Self { major, minor, patch: 0 }
    }

    pub(crate) fn modelled(self) -> model::Glibc {
        model::Glibc {
            major: lungo::Nat::from(self.major),
            minor: lungo::Nat::from(self.minor),
            patch: lungo::Nat::from(self.patch),
        }
    }

    /// The release a version name of an ELF file's needs stands for:
    /// `GLIBC_2.35`, or a marker glibc introduced as a version name. `None` for
    /// another library's name, and for one no release number places
    /// (`GLIBC_PRIVATE`), which the loader alone can judge.
    fn of_version_name(name: &str) -> Option<Self> {
        match name {
            "GLIBC_ABI_DT_RELR" => Some(Self::new(2, 36)),
            name => name.strip_prefix("GLIBC_")?.parse().ok(),
        }
    }
}

impl FromStr for GlibcVersion {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let numbers: Option<Vec<u32>> = text
            .split('.')
            .map(|part| part.bytes().all(|b| b.is_ascii_digit()).then(|| part.parse().ok()).flatten())
            .collect();
        match numbers.as_deref() {
            Some([major, minor]) => Ok(Self::new(*major, *minor)),
            Some([major, minor, patch]) => Ok(Self { major: *major, minor: *minor, patch: *patch }),
            _ => Err(format!("'{text}' is not a glibc release, which is two or three numbers, as 2.35")),
        }
    }
}

impl fmt::Display for GlibcVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)?;
        if self.patch != 0 {
            write!(f, ".{}", self.patch)?;
        }
        Ok(())
    }
}

impl Serialize for GlibcVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for GlibcVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// The system a host installs and starts cartridges on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSystem {
    /// `{os}-{arch}`, as a registry names it
    /// ([`crate::bifaci::cartridge_repo::host_platform`]).
    pub platform: String,
    /// Its glibc; `None` for a system that is not Linux.
    pub glibc: Option<GlibcVersion>,
}

impl HostSystem {
    /// The system this process runs on. Its glibc is asked of the C library
    /// the process runs on. A Linux process that runs on another one has no
    /// answer to give, and says so: whether a cartridge starts here is never
    /// guessed.
    pub fn current() -> Self {
        Self { platform: crate::bifaci::cartridge_repo::host_platform(), glibc: system_glibc() }
    }

    /// Whether this system runs a build that asks for `needs`.
    pub fn runs(&self, needs: Option<GlibcVersion>) -> bool {
        model::runs(needs.map(GlibcVersion::modelled), self.glibc.map(GlibcVersion::modelled))
    }

    /// Why this system cannot start the cartridge installed in `version_dir`
    /// with the entry point `entry`, read from its files and with nothing
    /// started: `None` when nothing in them says it cannot. The entry and every
    /// shared library beside it are read, since the loader asks for what each
    /// of them needs. An entry that is no Linux program (a script, another
    /// system's) says nothing here.
    pub fn refuses(&self, name: &str, version: &str, version_dir: &Path, entry: &Path) -> Option<String> {
        if !self.platform.starts_with("linux-") {
            return None;
        }
        let program = ElfNeeds::read(entry).ok().flatten()?;
        let arch = self.platform.trim_start_matches("linux-");
        if let Some(built_for) = program.architecture.filter(|built_for| *built_for != arch) {
            return Some(format!(
                "{name} {version} is a program for {built_for}, and this system is {arch}"
            ));
        }
        let beside = std::fs::read_dir(version_dir)
            .into_iter()
            .flatten()
            .filter_map(|file| Some(file.ok()?.path()))
            .filter(|path| path != entry)
            .filter_map(|path| ElfNeeds::read(&path).ok().flatten()?.glibc);
        let needs = program.glibc.into_iter().chain(beside).max();
        (!self.runs(needs)).then(|| {
            format!(
                "{name} {version} needs glibc {} or later, and this system has {}",
                needs.expect("a build that asks for none runs"),
                self.glibc.expect("a Linux system's glibc")
            )
        })
    }
}

/// The glibc this process runs on.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn system_glibc() -> Option<GlibcVersion> {
    // SAFETY: glibc answers a static, NUL-terminated string.
    let version = unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) };
    let version = version.to_str().expect("glibc names its version in ASCII");
    Some(version.parse().unwrap_or_else(|e| panic!("glibc says its version is one it is not: {e}")))
}

#[cfg(all(target_os = "linux", not(target_env = "gnu")))]
fn system_glibc() -> Option<GlibcVersion> {
    panic!(
        "this program is built for a Linux C library other than glibc, and cannot say which glibc the cartridges it \
         starts would run on"
    )
}

#[cfg(not(target_os = "linux"))]
fn system_glibc() -> Option<GlibcVersion> {
    None
}

/// What a 64-bit little-endian ELF file, a program or a shared library, asks of
/// the system that loads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ElfNeeds {
    /// The architecture it is for, as a platform names it; `None` for one this
    /// does not know.
    architecture: Option<&'static str>,
    /// The newest glibc it names, a need marked weak included: the loader
    /// starts a program whose weak need is missing, and says so on standard
    /// error every time.
    glibc: Option<GlibcVersion>,
}

const SHT_GNU_VERNEED: u32 = 0x6fff_fffe;

impl ElfNeeds {
    /// Read from the headers and the version needs alone: a library a CUDA
    /// build carries is hundreds of megabytes. `None` for a file that is not
    /// such an ELF file.
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        let mut file = File::open(path)?;
        let mut header = [0u8; 64];
        if file.read_exact(&mut header).is_err() || !header.starts_with(b"\x7fELF\x02\x01") {
            return Ok(None);
        }
        let architecture = match u16_at(&header, 18)? {
            62 => Some("x86_64"),
            183 => Some("arm64"),
            _ => None,
        };
        let mut needs = Self { architecture, glibc: None };
        let (table, size, count) =
            (u64_at(&header, 0x28)?, u64::from(u16_at(&header, 0x3A)?), u64::from(u16_at(&header, 0x3C)?));
        if table == 0 || size < 64 {
            return Ok(Some(needs));
        }
        let sections = read_at(&mut file, table, size * count)?;
        let section = |index: usize| -> std::io::Result<(u32, u64, u64, u32, u32)> {
            let at = index * size as usize;
            Ok((
                u32_at(&sections, at + 0x04)?,
                u64_at(&sections, at + 0x18)?,
                u64_at(&sections, at + 0x20)?,
                u32_at(&sections, at + 0x28)?,
                u32_at(&sections, at + 0x2C)?,
            ))
        };
        for index in 0..count as usize {
            let (kind, offset, size, link, libraries) = section(index)?;
            if kind != SHT_GNU_VERNEED {
                continue;
            }
            let (_, names_offset, names_size, _, _) = section(link as usize)?;
            let names = read_at(&mut file, names_offset, names_size)?;
            let body = read_at(&mut file, offset, size)?;
            let mut library = 0usize;
            for _ in 0..libraries {
                let mut need = library + u32_at(&body, library + 8)? as usize;
                for _ in 0..u16_at(&body, library + 2)? {
                    let start = u32_at(&body, need + 8)? as usize;
                    let name = names.get(start..).unwrap_or_default();
                    let name = name.split(|b| *b == 0).next().unwrap_or_default();
                    let version = std::str::from_utf8(name).ok().and_then(GlibcVersion::of_version_name);
                    needs.glibc = needs.glibc.max(version);
                    need += u32_at(&body, need + 12)? as usize;
                }
                library += u32_at(&body, library + 12)? as usize;
            }
        }
        Ok(Some(needs))
    }
}

/// `len` bytes at `offset`; a file that ends before them is not read as one
/// that says nothing.
fn read_at(file: &mut File, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(len).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(bytes)
}

fn bytes_at<const N: usize>(bytes: &[u8], at: usize) -> std::io::Result<[u8; N]> {
    at.checked_add(N)
        .and_then(|end| bytes.get(at..end))
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| std::io::ErrorKind::UnexpectedEof.into())
}

fn u16_at(bytes: &[u8], at: usize) -> std::io::Result<u16> {
    bytes_at(bytes, at).map(u16::from_le_bytes)
}

fn u32_at(bytes: &[u8], at: usize) -> std::io::Result<u32> {
    bytes_at(bytes, at).map(u32::from_le_bytes)
}

fn u64_at(bytes: &[u8], at: usize) -> std::io::Result<u64> {
    bytes_at(bytes, at).map(u64::from_le_bytes)
}

#[cfg(test)]
#[path = "system_tests.rs"]
pub(crate) mod tests;
