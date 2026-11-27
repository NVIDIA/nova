// SPDX-License-Identifier: GPL-2.0 or MIT

//! Firmware binary parser for Mali CSF (Command Stream Frontend) GPU.
//!
//! This module implements a parser for the Mali GPU firmware binary format. The firmware
//! file contains a header followed by a sequence of entries, each describing how to load
//! firmware sections into the MCU (Microcontroller Unit) memory. The parser extracts section
//! metadata including:
//! - Virtual address ranges where sections should be mapped
//! - Data ranges (byte offsets) within the firmware binary
//! - Section flags (permissions, cache modes)

use core::{
    mem::size_of,
    ops::Range, //
};

use kernel::{
    bitfield,
    device::Device,
    num::{
        casts::FromSafeCast,
        Bounded, //
    },
    prelude::*,
    sizes::SizeConstants, //
};

use crate::{
    fw::{
        CacheMode,
        SectionFlags,
        CSF_MCU_SHARED_REGION_START, //
    },
    vm::{
        VmFlag,
        VmMapFlags, //
    }, //
};

/// A parsed firmware section ready for loading into MCU memory.
///
/// Represents a single firmware section extracted from the firmware binary, containing
/// all information needed to map the section's data into the MCU's virtual address space.
pub(super) struct ParsedSection {
    /// Byte offset range within the firmware binary where this section's data resides.
    pub(super) data_range: Range<u32>,
    /// MCU virtual address range where this section should be mapped.
    pub(super) va: Range<u32>,
    /// Memory protection and caching flags for the mapping.
    pub(super) vm_map_flags: VmMapFlags,
}

/// A bare-bones `std::io::Cursor<[u8]>` clone to keep track of the current position in the
/// firmware binary.
///
/// Provides methods to sequentially read primitive types and byte arrays from the firmware
/// binary while maintaining the current read position.
struct Cursor<'a> {
    dev: &'a Device,
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(dev: &'a Device, data: &'a [u8]) -> Self {
        Self { dev, data, pos: 0 }
    }

    fn len(&self) -> usize {
        self.data.len()
    }

    fn pos(&self) -> usize {
        self.pos
    }

    /// Returns a view into the cursor's data.
    ///
    /// This spawns a new cursor, leaving the current cursor unchanged.
    fn view(&self, range: Range<usize>) -> Result<Cursor<'_>> {
        if range.start < self.pos || range.end > self.data.len() {
            dev_err!(
                self.dev,
                "Invalid cursor range {:?} for data of length {}",
                range,
                self.data.len()
            );

            Err(EINVAL)
        } else {
            Ok(Self {
                dev: self.dev,
                data: &self.data[range],
                pos: 0,
            })
        }
    }

    /// Reads a slice of bytes from the current position and advances the cursor.
    ///
    /// Returns an error if the read would exceed the data bounds.
    fn read(&mut self, nbytes: usize) -> Result<&[u8]> {
        let start = self.pos;
        let end = start + nbytes;

        if end > self.data.len() {
            dev_err!(
                self.dev,
                "Invalid firmware file: read of size {} at position {} is out of bounds",
                nbytes,
                start,
            );
            return Err(EINVAL);
        }

        self.pos += nbytes;
        Ok(&self.data[start..end])
    }

    /// Reads a little-endian `u8` from the current position and advances the cursor.
    fn read_u8(&mut self) -> Result<u8> {
        let bytes = self.read(size_of::<u8>())?;
        Ok(bytes[0])
    }

    /// Reads a little-endian `u16` from the current position and advances the cursor.
    fn read_u16(&mut self) -> Result<u16> {
        let bytes: [u8; 2] = self
            .read(size_of::<u16>())?
            .try_into()
            .map_err(|_| EINVAL)?;

        Ok(u16::from_le_bytes(bytes))
    }

    /// Reads a little-endian `u32` from the current position and advances the cursor.
    fn read_u32(&mut self) -> Result<u32> {
        let bytes: [u8; 4] = self
            .read(size_of::<u32>())?
            .try_into()
            .map_err(|_| EINVAL)?;

        Ok(u32::from_le_bytes(bytes))
    }

    /// Advances the cursor position by the specified number of bytes.
    ///
    /// Returns an error if the advance would exceed the data bounds.
    fn advance(&mut self, nbytes: usize) -> Result {
        if self.pos + nbytes > self.data.len() {
            dev_err!(
                self.dev,
                "Invalid firmware file: advance of size {} at position {} is out of bounds",
                nbytes,
                self.pos,
            );
            return Err(EINVAL);
        }
        self.pos += nbytes;
        Ok(())
    }
}

/// Parser for Mali CSF GPU firmware binaries.
///
/// Parses the firmware binary format, extracting section metadata including virtual
/// address ranges, data offsets, and memory protection flags needed to load firmware
/// into the MCU's memory.
pub(super) struct FwParser<'a> {
    cursor: Cursor<'a>,
}

impl<'a> FwParser<'a> {
    /// Creates a new firmware parser for the given firmware binary data.
    pub(super) fn new(dev: &'a Device, data: &'a [u8]) -> Self {
        Self {
            cursor: Cursor::new(dev, data),
        }
    }

    /// Parses the firmware binary and returns a collection of parsed sections.
    ///
    /// This method validates the firmware header and iterates through all entries
    /// in the binary, extracting section information needed for loading.
    pub(super) fn parse(&mut self) -> Result<KVec<ParsedSection>> {
        let fw_header = self.parse_fw_header()?;
        let header_end = usize::from_safe_cast(fw_header.size);

        let mut parsed_sections = KVec::new();
        while self.cursor.pos() < header_end {
            let entry_section = self.parse_entry(header_end)?;

            if let Some(inner) = entry_section.inner {
                if parsed_sections.iter().any(|other: &ParsedSection| {
                    inner.va.start < other.va.end && other.va.start < inner.va.end
                }) {
                    dev_err!(
                        self.cursor.dev,
                        "Firmware virtual address range {:#x}..{:#x} overlaps another section",
                        inner.va.start,
                        inner.va.end
                    );
                    return Err(EINVAL);
                }

                parsed_sections.push(inner, GFP_KERNEL)?;
            }
        }

        if parsed_sections.is_empty() {
            dev_err!(self.cursor.dev, "Firmware contains no loadable sections");
            return Err(EINVAL);
        }

        Ok(parsed_sections)
    }

    fn parse_fw_header(&mut self) -> Result<FirmwareHeader> {
        let fw_header: FirmwareHeader = match FirmwareHeader::new(&mut self.cursor) {
            Ok(fw_header) => fw_header,
            Err(e) => {
                dev_err!(self.cursor.dev, "Invalid firmware file: {}", e.to_errno());
                return Err(e);
            }
        };

        if usize::from_safe_cast(fw_header.size) > self.cursor.len() {
            dev_err!(self.cursor.dev, "Firmware image is truncated");
            return Err(EINVAL);
        }
        Ok(fw_header)
    }

    fn parse_entry(&mut self, header_end: usize) -> Result<EntrySection> {
        let entry_start = self.cursor.pos();

        let entry_header_end = entry_start
            .checked_add(size_of::<EntryHeader>())
            .ok_or(EINVAL)?;

        if entry_header_end > header_end {
            dev_err!(
                self.cursor.dev,
                "Firmware entry header at {:#x} exceeds header region ending at {:#x}",
                entry_start,
                header_end
            );
            return Err(EINVAL);
        }

        let entry_section = EntrySection {
            entry_hdr: EntryHeader::from_raw(self.cursor.read_u32()?),
            inner: None,
        };

        let firmware_size = self.cursor.len();
        let entry_size = usize::from(entry_section.entry_hdr.size());

        if self.cursor.pos() % size_of::<u32>() != 0
            || entry_size % size_of::<u32>() != 0
            || entry_size < size_of::<EntryHeader>()
        {
            dev_err!(
                self.cursor.dev,
                "Firmware entry isn't 32 bit aligned, offset={:#x} size={:#x}",
                self.cursor.pos() - size_of::<u32>(),
                entry_size
            );
            return Err(EINVAL);
        }

        let entry_end = entry_start.checked_add(entry_size).ok_or(EINVAL)?;

        if entry_end > header_end {
            dev_err!(
                self.cursor.dev,
                "Firmware entry at {:#x} extends beyond header region ending at {:#x}",
                entry_start,
                header_end
            );
            return Err(EINVAL);
        }

        let section_hdr_size = entry_size - size_of::<EntryHeader>();

        let entry_section = {
            let mut entry_cursor = self.cursor.view(self.cursor.pos()..entry_end)?;

            match entry_section.entry_hdr.entry_type() {
                Ok(EntryType::Iface) => Ok(EntrySection {
                    entry_hdr: entry_section.entry_hdr,
                    inner: Self::parse_section_entry(&mut entry_cursor, firmware_size)?,
                }),
                Ok(
                    EntryType::Config
                    | EntryType::FutfTest
                    | EntryType::TraceBuffer
                    | EntryType::TimelineMetadata
                    | EntryType::BuildInfoMetadata,
                ) => Ok(entry_section),

                Err(_) => {
                    if entry_section.entry_hdr.optional() {
                        Ok(entry_section)
                    } else {
                        dev_err!(
                            self.cursor.dev,
                            "Failed to handle firmware entry type: {}",
                            entry_section.entry_hdr.entry_type_raw().get()
                        );
                        Err(EINVAL)
                    }
                }
            }
        };

        if entry_section.is_ok() {
            self.cursor.advance(section_hdr_size)?;
        }

        entry_section
    }

    fn parse_section_entry(
        entry_cursor: &mut Cursor<'_>,
        firmware_size: usize,
    ) -> Result<Option<ParsedSection>> {
        let section_hdr: SectionHeader = SectionHeader::new(entry_cursor)?;

        if section_hdr.data.end < section_hdr.data.start {
            dev_err!(
                entry_cursor.dev,
                "Firmware corrupted, data.end < data.start (0x{:x} < 0x{:x})",
                section_hdr.data.end,
                section_hdr.data.start
            );
            return Err(EINVAL);
        }

        if usize::from_safe_cast(section_hdr.data.end) > firmware_size {
            dev_err!(
                entry_cursor.dev,
                "Firmware data range {:#x}..{:#x} exceeds firmware size {:#x}",
                section_hdr.data.start,
                section_hdr.data.end,
                firmware_size,
            );
            return Err(EINVAL);
        }

        if section_hdr.va.start % u32::SZ_4K != 0 || section_hdr.va.end % u32::SZ_4K != 0 {
            dev_err!(
                entry_cursor.dev,
                "Firmware virtual address range {:#x}..{:#x} is not page aligned",
                section_hdr.va.start,
                section_hdr.va.end
            );
            return Err(EINVAL);
        }

        if section_hdr.section_flags.prot() {
            dev_dbg!(
                entry_cursor.dev,
                "Firmware protected mode entry not supported, ignoring"
            );
            return Ok(None);
        }

        if section_hdr.va.start == CSF_MCU_SHARED_REGION_START
            && !section_hdr.section_flags.shared()
        {
            dev_err!(
                entry_cursor.dev,
                "Interface at 0x{:x} must be shared",
                CSF_MCU_SHARED_REGION_START
            );
            return Err(EINVAL);
        }

        if section_hdr.data.len() > section_hdr.va.len() {
            dev_err!(
                entry_cursor.dev,
                "Firmware corrupted, section data exceeds section size"
            );
            return Err(EINVAL);
        }

        if section_hdr.va.is_empty() {
            return Ok(None);
        }

        let mut vm_map_flags = VmMapFlags::empty();

        if !section_hdr.section_flags.write() {
            vm_map_flags |= VmFlag::Readonly;
        }

        if !section_hdr.section_flags.exec() {
            vm_map_flags |= VmFlag::Noexec;
        }

        // TODO: As in Panthor, map coherent firmware sections uncached until the VM
        // supports a coherent mapping attribute.
        if section_hdr.section_flags.cache_mode() != CacheMode::Cached {
            vm_map_flags |= VmFlag::Uncached;
        }

        Ok(Some(ParsedSection {
            data_range: section_hdr.data.clone(),
            va: section_hdr.va,
            vm_map_flags,
        }))
    }
}

/// Firmware binary header containing version and size information.
///
/// The header is located at the beginning of the firmware binary and contains
/// a magic value for validation, version information, and the total size of
/// all structured headers that follow.
#[expect(dead_code)]
struct FirmwareHeader {
    /// Magic value to check binary validity.
    magic: u32,

    /// Minor firmware version.
    minor: u8,

    /// Major firmware version.
    major: u8,

    /// Padding. Must be set to zero.
    _padding1: u16,

    /// Firmware version hash.
    version_hash: u32,

    /// Padding. Must be set to zero.
    _padding2: u32,

    /// Total size of all the structured data headers at beginning of firmware binary.
    size: u32,
}

impl FirmwareHeader {
    const FW_BINARY_MAGIC: u32 = 0xc3f13a6e;
    const FW_BINARY_MAJOR_MAX: u8 = 0;

    /// Reads and validates a firmware header from the cursor.
    ///
    /// Verifies the magic value, version compatibility, and padding fields.
    fn new(cursor: &mut Cursor<'_>) -> Result<Self> {
        let magic = cursor.read_u32()?;
        if magic != Self::FW_BINARY_MAGIC {
            dev_err!(cursor.dev, "Invalid firmware magic");
            return Err(EINVAL);
        }

        let minor = cursor.read_u8()?;
        let major = cursor.read_u8()?;

        if major > Self::FW_BINARY_MAJOR_MAX {
            dev_err!(
                cursor.dev,
                "Unsupported firmware binary header version {}.{} (expected {}.x)",
                major,
                minor,
                Self::FW_BINARY_MAJOR_MAX
            );
            return Err(EINVAL);
        }

        let padding1 = cursor.read_u16()?;
        let version_hash = cursor.read_u32()?;
        let padding2 = cursor.read_u32()?;
        let size = cursor.read_u32()?;

        if padding1 != 0 || padding2 != 0 {
            dev_err!(
                cursor.dev,
                "Invalid firmware file: header padding is not zero"
            );
            return Err(EINVAL);
        }

        let fw_header = Self {
            magic,
            minor,
            major,
            _padding1: padding1,
            version_hash,
            _padding2: padding2,
            size,
        };

        Ok(fw_header)
    }
}

/// Firmware section header for loading binary sections into MCU memory.
#[derive(Debug)]
struct SectionHeader {
    section_flags: SectionFlags,
    /// MCU virtual range to map this binary section to.
    va: Range<u32>,
    /// References the data in the FW binary.
    data: Range<u32>,
}

impl SectionHeader {
    /// Reads and validates a section header from the cursor.
    ///
    /// Parses section flags, virtual address range, and data range from the firmware binary.
    fn new(cursor: &mut Cursor<'_>) -> Result<Self> {
        let section_flags = SectionFlags::try_from_fw(cursor.read_u32()?)?;

        let va_start = cursor.read_u32()?;
        let va_end = cursor.read_u32()?;

        let va = va_start..va_end;

        if va.end < va.start {
            dev_err!(
                cursor.dev,
                "Invalid firmware file: VA end precedes start at pos {}",
                cursor.pos(),
            );
            return Err(EINVAL);
        }

        let data_start = cursor.read_u32()?;
        let data_end = cursor.read_u32()?;
        let data = data_start..data_end;

        Ok(Self {
            section_flags,
            va,
            data,
        })
    }
}

/// A firmware entry containing a header and optional parsed section data.
///
/// Represents a single entry in the firmware binary, which may contain loadable
/// section data or metadata that doesn't require loading.
struct EntrySection {
    entry_hdr: EntryHeader,
    inner: Option<ParsedSection>,
}

bitfield! {
    /// Header for a firmware entry, packed into a single u32.
    struct EntryHeader(u32) {
        /// Entry type.
        7:0 entry_type_raw;
        /// Size in bytes.
        15:8 size;
        /// Optional flag.
        31:31 optional => bool;
    }
}

impl EntryHeader {
    fn entry_type(&self) -> Result<EntryType> {
        EntryType::try_from(self.entry_type_raw())
    }
}

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum EntryType {
    /// Host <-> FW interface.
    Iface = 0,
    /// FW config.
    Config = 1,
    /// Unit tests.
    FutfTest = 2,
    /// Trace buffer interface.
    TraceBuffer = 3,
    /// Timeline metadata interface.
    TimelineMetadata = 4,
    /// Metadata about how the FW binary was built.
    BuildInfoMetadata = 6,
}

impl TryFrom<Bounded<u32, 8>> for EntryType {
    type Error = Error;

    fn try_from(value: Bounded<u32, 8>) -> Result<Self, Self::Error> {
        match value.get() {
            0 => Ok(EntryType::Iface),
            1 => Ok(EntryType::Config),
            2 => Ok(EntryType::FutfTest),
            3 => Ok(EntryType::TraceBuffer),
            4 => Ok(EntryType::TimelineMetadata),
            6 => Ok(EntryType::BuildInfoMetadata),
            _ => Err(EINVAL),
        }
    }
}

#[kunit_tests(tyr_fw_parser)]
mod tests {
    use super::*;

    use kernel::faux;

    /// Appends little-endian values to a firmware image.
    struct Writer(KVec<u8>);

    impl Writer {
        fn write_u8(&mut self, value: u8) -> Result {
            self.0.push(value, GFP_KERNEL)?;
            Ok(())
        }

        fn write_u16(&mut self, value: u16) -> Result {
            self.0.extend_from_slice(&value.to_le_bytes(), GFP_KERNEL)?;
            Ok(())
        }

        fn write_u32(&mut self, value: u32) -> Result {
            self.0.extend_from_slice(&value.to_le_bytes(), GFP_KERNEL)?;
            Ok(())
        }
    }

    /// A firmware image with two entries.
    ///
    /// It has a field for each value that a test changes. [`Image::to_bytes()`] writes the other
    /// values as zero.
    struct Image {
        magic: u32,
        major: u8,
        /// The padding after the version hash.
        padding: u32,
        /// Size of the firmware header and the entries, in bytes.
        header_size: u32,
        entries: [Entry; 2],
        /// Size of the section data after the entries, in bytes.
        data_size: u32,
    }

    /// An entry of an [`Image`].
    struct Entry {
        entry_type: u8,
        /// Size of the entry, in bytes.
        size: u8,
        flags: u32,
        va: Range<u32>,
        data: Range<u32>,
    }

    impl Image {
        /// Returns a well-formed image of 72 bytes.
        ///
        /// The first section has 4 bytes of data. The second section is at the start of the shared
        /// region.
        fn new() -> Self {
            Self {
                magic: FirmwareHeader::FW_BINARY_MAGIC,
                major: 0,
                padding: 0,
                // A firmware header of 20 bytes and two entries of 24 bytes.
                header_size: 68,
                entries: [
                    Entry {
                        // An interface entry.
                        entry_type: 0,
                        // An entry header of 4 bytes and a section header of 20 bytes.
                        size: 24,
                        flags: SectionFlags::READ_MASK,
                        va: 0x0..0x1000,
                        data: 68..72,
                    },
                    Entry {
                        entry_type: 0,
                        size: 24,
                        flags: SectionFlags::READ_MASK | SectionFlags::SHARED_MASK,
                        va: CSF_MCU_SHARED_REGION_START..CSF_MCU_SHARED_REGION_START + 0x1000,
                        data: 72..72,
                    },
                ],
                data_size: 4,
            }
        }

        /// Writes the headers in the order in which the parser reads them, followed by the data.
        fn to_bytes(&self) -> Result<KVec<u8>> {
            let minor = 0;
            let padding1 = 0;
            let version_hash = 0;

            let mut w = Writer(KVec::new());

            w.write_u32(self.magic)?;
            w.write_u8(minor)?;
            w.write_u8(self.major)?;
            w.write_u16(padding1)?;
            w.write_u32(version_hash)?;
            w.write_u32(self.padding)?;
            w.write_u32(self.header_size)?;

            for entry in &self.entries {
                // The entry header has the type in bits 7:0 and the size in bits 15:8.
                w.write_u32(u32::from(entry.entry_type) | (u32::from(entry.size) << 8))?;

                w.write_u32(entry.flags)?;
                w.write_u32(entry.va.start)?;
                w.write_u32(entry.va.end)?;
                w.write_u32(entry.data.start)?;
                w.write_u32(entry.data.end)?;
            }

            for _ in 0..self.data_size {
                w.write_u8(0)?;
            }

            Ok(w.0)
        }

        /// Writes the image and parses it.
        fn parse(&self) -> Result<KVec<ParsedSection>> {
            parse_bytes(&self.to_bytes()?)
        }
    }

    /// Parses a firmware image.
    fn parse_bytes(image: &[u8]) -> Result<KVec<ParsedSection>> {
        let reg = faux::Registration::new(c"tyr-fw-parser-kunit", None)?;

        FwParser::new(reg.as_ref().as_ref(), image).parse()
    }

    /// The well-formed image parses into one section for each entry.
    #[test]
    fn well_formed_image() -> Result {
        let image = Image::new();
        let sections = image.parse()?;

        assert_eq!(sections.len(), image.entries.len());
        for (section, entry) in sections.iter().zip(&image.entries) {
            assert_eq!(section.va, entry.va);
            assert_eq!(section.data_range, entry.data);
        }

        Ok(())
    }

    /// A file that ends inside the firmware header is rejected.
    #[test]
    fn truncated_firmware_header() -> Result {
        let image = Image::new().to_bytes()?;

        // The first 16 of the 20 bytes of the firmware header.
        assert_eq!(parse_bytes(&image[..16]).err(), Some(EINVAL));

        Ok(())
    }

    /// A file with the wrong magic is rejected.
    #[test]
    fn wrong_magic() {
        let mut image = Image::new();
        image.magic = 0;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// A major version other than 0 is rejected.
    #[test]
    fn unsupported_major_version() {
        let mut image = Image::new();
        image.major = 1;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Padding after the version hash that is not zero is rejected.
    #[test]
    fn nonzero_padding() {
        let mut image = Image::new();
        image.padding = 1;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Headers that are larger than the file are rejected.
    #[test]
    fn headers_larger_than_file() {
        let mut image = Image::new();
        // The file is 72 bytes long.
        image.header_size = 76;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// An image with no loadable section is rejected.
    #[test]
    fn no_loadable_section() {
        let mut image = Image::new();
        // The headers end with the firmware header.
        image.header_size = 20;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Headers that end inside an entry header are rejected.
    #[test]
    fn truncated_entry_header() {
        let mut image = Image::new();
        // The entries end at byte 68. A third entry header would end at byte 72.
        image.header_size = 70;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// An entry that is smaller than its own header is rejected.
    #[test]
    fn entry_smaller_than_its_header() {
        let mut image = Image::new();
        image.entries[0].size = 0;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// An entry with a size that is not a multiple of 4 is rejected.
    #[test]
    fn unaligned_entry_size() {
        let mut image = Image::new();
        // The second entry is 25 bytes long, and the headers end where it ends.
        image.entries[1].size = 25;
        image.header_size = 69;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// An entry that ends past the headers is rejected.
    #[test]
    fn entry_larger_than_headers() {
        let mut image = Image::new();
        // The first entry starts at byte 20. It now ends at byte 72, 4 bytes past the headers.
        image.entries[0].size = 52;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// An entry of an unknown type that is not optional is rejected.
    #[test]
    fn unknown_entry_type() {
        let mut image = Image::new();
        image.entries[0].entry_type = 0xff;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Section flags that the driver does not know are rejected.
    #[test]
    fn unknown_section_flags() {
        let mut image = Image::new();
        // Bit 6 is not a section flag.
        image.entries[0].flags = 1 << 6;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// A VA range that ends before it starts is rejected.
    #[test]
    fn section_va_end_before_start() {
        let mut image = Image::new();
        // The VA range ends at 0x1000.
        image.entries[0].va.start = 0x2000;
        // Without data, the VA range is the section's only defect.
        image.entries[0].data.end = 68;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Section data that ends before it starts is rejected.
    #[test]
    fn section_data_end_before_start() {
        let mut image = Image::new();
        // The data starts at byte 68.
        image.entries[0].data.end = 64;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Section data that ends past the file is rejected.
    #[test]
    fn section_data_past_end_of_file() {
        let mut image = Image::new();
        // The file is 72 bytes long.
        image.entries[0].data.end = 76;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// A VA range that is not page aligned is rejected.
    #[test]
    fn section_va_not_page_aligned() {
        let mut image = Image::new();
        image.entries[0].va.start = 0x800;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// A section at the start of the shared region that is not shared is rejected.
    #[test]
    fn shared_region_not_shared() {
        let mut image = Image::new();
        image.entries[1].flags = SectionFlags::READ_MASK;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Loadable sections with overlapping VA ranges are rejected.
    #[test]
    fn overlapping_sections() {
        let mut image = Image::new();
        // The second section is the page at `second`.
        let second = image.entries[1].va.start;

        // The first section ends where the second one starts.
        image.entries[0].va = second - 0x1000..second;
        assert!(image.parse().is_ok());

        // The first section starts where the second one ends.
        image.entries[0].va = second + 0x1000..second + 0x2000;
        assert!(image.parse().is_ok());

        // The first section covers the page below the second one and the second one.
        image.entries[0].va = second - 0x1000..second + 0x1000;
        assert_eq!(image.parse().err(), Some(EINVAL));

        // The second section covers three pages, and the first one is the page in the middle.
        image.entries[0].va = second + 0x1000..second + 0x2000;
        image.entries[1].va = second..second + 0x3000;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Section data that is larger than the VA range of the section is rejected.
    #[test]
    fn section_data_larger_than_va_range() {
        let mut image = Image::new();
        // The first section spans one page and its data starts at byte 68. The file holds one page
        // and one byte of data.
        image.data_size = 0x1001;

        // One page of data fits.
        image.entries[0].data.end = 68 + 0x1000;
        assert!(image.parse().is_ok());

        // One more byte does not.
        image.entries[0].data.end = 68 + 0x1001;
        assert_eq!(image.parse().err(), Some(EINVAL));
    }

    /// Section data in a section with an empty VA range is rejected.
    #[test]
    fn section_data_in_empty_va_range() -> Result {
        let mut image = Image::new();
        image.entries[0].va.end = 0x0;

        // Without data, the section is skipped.
        image.entries[0].data.end = 68;
        assert_eq!(image.parse()?.len(), 1);

        // With 4 bytes of data, it is rejected.
        image.entries[0].data.end = 72;
        assert_eq!(image.parse().err(), Some(EINVAL));

        Ok(())
    }
}
