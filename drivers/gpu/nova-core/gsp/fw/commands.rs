// SPDX-License-Identifier: GPL-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.

use core::{
    num::NonZero,
    ops::Range, //
};

use kernel::{
    alloc::ArrayVec,
    bitfield,
    device,
    num::casts::IntoSafeCast,
    page,
    pci,
    prelude::*,
    transmute::{
        AsBytes,
        FromBytes, //
    }, //
};

use crate::{
    driver::GpuBar,
    gpu::Chipset,
    gsp::{
        commands::GspStaticInfo,
        nvkv::{
            nvkv_decode,
            nvkv_encode,
            Accumulated,
            Encodable,
            Encoder,
            Key,
            Required,
            TruncatingArray, //
        },
        GSP_PAGE_SIZE, //
    },
    vgpu::VgpuState, //
};

use super::r570_144 as bindings;

/// Payload of the `GspSetSystemInfo` command.
#[repr(transparent)]
pub(crate) struct GspSetSystemInfo {
    inner: bindings::GspSystemInfo,
}
static_assert!(size_of::<GspSetSystemInfo>() < GSP_PAGE_SIZE);

impl GspSetSystemInfo {
    /// Builds the VF topology passed to GSP-RM as part of the system information.
    fn build_vf_info(
        dev: &pci::Device<device::Bound>,
        vgpu_state: VgpuState,
    ) -> Result<bindings::GSP_VF_INFO> {
        let VgpuState::Enabled { total_vfs } = vgpu_state else {
            return Ok(Zeroable::zeroed());
        };

        let sriov = dev
            .config_space_extended()?
            .find_ext_capability::<pci::ExtSriovRegs>()?
            .ok_or(ENODEV)?;

        let mut vf_bars = sriov.vf_bars()?;
        let bar0 = vf_bars.next().ok_or(EINVAL)?;
        let bar1 = vf_bars.next().ok_or(EINVAL)?;
        let bar2 = vf_bars.next().ok_or(EINVAL)?;

        Ok(bindings::GSP_VF_INFO {
            totalVFs: u32::from(total_vfs.get()),
            firstVFOffset: u32::from(sriov.first_vf_offset()),
            FirstVFBar0Address: bar0.address,
            FirstVFBar1Address: bar1.address,
            FirstVFBar2Address: bar2.address,
            b64bitBar0: u8::from(bar0.is_64bit),
            b64bitBar1: u8::from(bar1.is_64bit),
            b64bitBar2: u8::from(bar2.is_64bit),
            ..Zeroable::zeroed()
        })
    }

    /// Returns an in-place initializer for the `GspSetSystemInfo` command.
    pub(crate) fn init<'a>(
        dev: &'a pci::Device<device::Bound>,
        chipset: Chipset,
        vgpu_state: VgpuState,
    ) -> impl Init<Self, Error> + 'a {
        type InnerGspSystemInfo = bindings::GspSystemInfo;
        let (pci_config_mirror_base, pci_config_mirror_size) = chipset
            .pci_config_mirror_range()
            .map_or((0, 0), |range| (range.start, range.end - range.start));
        let init_inner = try_init!(InnerGspSystemInfo {
            gpuPhysAddr: dev.resource_start(GpuBar::Bar0.resource_index(dev)?)?,
            gpuPhysFbAddr: dev.resource_start(GpuBar::Bar1.resource_index(dev)?)?,
            gpuPhysInstAddr: dev.resource_start(GpuBar::Bar2.resource_index(dev)?)?,
            nvDomainBusDeviceFunc: u64::from(DomainBusDevice::new(dev)),

            // Using TASK_SIZE in r535_gsp_rpc_set_system_info() seems wrong because
            // TASK_SIZE is per-task. That's probably a design issue in GSP-RM though.
            maxUserVa: (1 << 47) - 4096,
            pciConfigMirrorBase: pci_config_mirror_base,
            pciConfigMirrorSize: pci_config_mirror_size,

            PCIDeviceID: (u32::from(dev.device_id()) << 16) | u32::from(dev.vendor_id().as_raw()),
            PCISubDeviceID: (u32::from(dev.subsystem_device_id()) << 16)
                | u32::from(dev.subsystem_vendor_id()),
            PCIRevisionID: u32::from(dev.revision_id()),
            bIsPrimary: 0,
            bPreserveVideoMemoryAllocations: 0,
            gspVFInfo: Self::build_vf_info(dev, vgpu_state)?,
            ..Zeroable::init_zeroed()
        });

        try_init!(GspSetSystemInfo {
            inner <- init_inner,
        })
    }
}

// SAFETY: These structs don't meet the no-padding requirements of AsBytes but
//         that is not a problem because they are not used outside the kernel.
unsafe impl AsBytes for GspSetSystemInfo {}

// SAFETY: These structs don't meet the no-padding requirements of FromBytes but
//         that is not a problem because they are not used outside the kernel.
unsafe impl FromBytes for GspSetSystemInfo {}

#[repr(transparent)]
pub(crate) struct PackedRegistryEntry(bindings::PACKED_REGISTRY_ENTRY);

impl PackedRegistryEntry {
    pub(crate) fn new(offset: u32, value: u32) -> Self {
        Self({
            bindings::PACKED_REGISTRY_ENTRY {
                nameOffset: offset,

                // We only support DWORD types for now. Support for other types
                // will come later if required.
                type_: cv!(bindings::REGISTRY_TABLE_ENTRY_TYPE_DWORD),
                __bindgen_padding_0: Default::default(),
                data: value,
                length: 0,
            }
        })
    }
}

// SAFETY: Padding is explicit and will not contain uninitialized data.
unsafe impl AsBytes for PackedRegistryEntry {}

/// Payload of the `SetRegistry` command.
#[repr(transparent)]
pub(crate) struct PackedRegistryTable {
    inner: bindings::PACKED_REGISTRY_TABLE,
}

impl PackedRegistryTable {
    pub(crate) fn init(num_entries: u32, size: u32) -> impl Init<Self> {
        type InnerPackedRegistryTable = bindings::PACKED_REGISTRY_TABLE;
        let init_inner = init!(InnerPackedRegistryTable {
            numEntries: num_entries,
            size,
            entries: Default::default()
        });

        init!(PackedRegistryTable { inner <- init_inner })
    }
}

// SAFETY: Padding is explicit and will not contain uninitialized data.
unsafe impl AsBytes for PackedRegistryTable {}

// SAFETY: This struct only contains integer types for which all bit patterns
// are valid.
unsafe impl FromBytes for PackedRegistryTable {}

/// Payload of the `GetGspStaticInfo` command and message.
#[repr(transparent)]
#[derive(Zeroable)]
pub(crate) struct GspStaticConfigInfo(bindings::GspStaticConfigInfo_t);

impl GspStaticConfigInfo {
    /// Returns a bytes array containing the (hopefully) zero-terminated name of this GPU.
    pub(crate) fn gpu_name_str(&self) -> [u8; GspStaticInfo::MAX_GPU_NAME_LEN] {
        self.0.gpuNameString
    }

    /// Returns a bytes array containing the (hopefully) zero-terminated short name of this GPU.
    pub(crate) fn gpu_short_name_str(&self) -> [u8; GspStaticInfo::MAX_GPU_NAME_LEN] {
        self.0.gpuShortNameString
    }

    /// Returns the 16-byte SHA-1 GPU identifier supplied by GSP-RM.
    ///
    /// GSP-RM reports the GID in binary SHA-1 form, which occupies the first 16 bytes of the
    /// GID info payload.
    pub(crate) fn gpu_gid(&self) -> [u8; GspStaticInfo::GID_LEN] {
        let mut gid = [0u8; GspStaticInfo::GID_LEN];
        gid.copy_from_slice(&self.0.gidInfo.data[..GspStaticInfo::GID_LEN]);
        gid
    }

    /// Returns the BAR1 Page Directory Entry base address.
    ///
    /// This is the root page table address for BAR1 virtual memory,
    /// set up by GSP-RM firmware.
    pub(crate) fn bar1_pde_base(&self) -> u64 {
        self.0.bar1PdeBase
    }

    /// Returns an iterator over valid FB regions from GSP firmware data.
    fn fb_regions(
        &self,
    ) -> impl Iterator<Item = &bindings::NV2080_CTRL_CMD_FB_GET_FB_REGION_FB_REGION_INFO> {
        let fb_info = &self.0.fbRegionInfoParams;
        fb_info
            .fbRegion
            .iter()
            .take(fb_info.numFBRegions.into_safe_cast())
            .filter(|reg| reg.limit >= reg.base)
    }

    /// Iterates over usable FB regions from GSP firmware data.
    ///
    /// Each yielded region is a [`Range<u64>`] suitable for driver memory allocation.
    /// Usable regions are those that satisfy all the following properties:
    /// - Are not reserved for firmware internal use.
    /// - Are not protected (hardware-enforced access restrictions).
    /// - Support compression (can use GPU memory compression for bandwidth).
    /// - Support ISO (isochronous memory for display requiring guaranteed bandwidth).
    pub(crate) fn usable_fb_regions(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        self.fb_regions().filter_map(|reg| {
            // Filter: not reserved, not protected, supports compression and ISO.
            if reg.reserved == 0
                && reg.bProtected == 0
                && reg.supportCompressed != 0
                && reg.supportISO != 0
            {
                reg.limit.checked_add(1).map(|end| reg.base..end)
            } else {
                None
            }
        })
    }

    /// Computes the exclusive end of the FB physical address space.
    pub(crate) fn total_fb_end(&self) -> Option<u64> {
        self.fb_regions().map(|reg| reg.limit).max()?.checked_add(1)
    }
}

// SAFETY: Padding is explicit and will not contain uninitialized data.
unsafe impl AsBytes for GspStaticConfigInfo {}

// SAFETY: This struct only contains integer types for which all bit patterns
// are valid.
unsafe impl FromBytes for GspStaticConfigInfo {}

/// Power level requested to the [`UnloadingGuestDriver`] command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
#[expect(unused)]
pub(crate) enum PowerStateLevel {
    /// Full unload.
    Level0 = bindings::NV2080_CTRL_GPU_SET_POWER_STATE_GPU_LEVEL_0,
    /// S3 (suspend to RAM).
    Level3 = bindings::NV2080_CTRL_GPU_SET_POWER_STATE_GPU_LEVEL_3,
    /// Hibernate (suspend to disk).
    Level7 = bindings::NV2080_CTRL_GPU_SET_POWER_STATE_GPU_LEVEL_7,
}

impl PowerStateLevel {
    /// Returns `true` if this state represents a power management transition, i.e. some GPU state
    /// must survive it (as opposed to a full unload).
    pub(crate) fn is_power_transition(self) -> bool {
        self != PowerStateLevel::Level0
    }
}

bitfield! {
    /// Flags of the `GSP_SUSPEND` GMC command.
    pub(crate) struct GspSuspendFlags(u64) {
        /// GSP is being suspended as part of a power management transition (S3, hibernate, etc.)
        /// rather than a full unload.
        0:0 pm_transition => bool;
        /// Hibernate (suspend to disk).
        2:2 hibernate => bool;
    }
}

impl From<PowerStateLevel> for GspSuspendFlags {
    fn from(level: PowerStateLevel) -> Self {
        Self::zeroed()
            .with_pm_transition(level.is_power_transition())
            .with_hibernate(level == PowerStateLevel::Level7)
    }
}

/// Payload of the `UnloadingGuestDriver` command and message.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Zeroable)]
pub(crate) struct UnloadingGuestDriver(bindings::rpc_unloading_guest_driver_v1F_07);

impl UnloadingGuestDriver {
    pub(crate) fn new(level: PowerStateLevel) -> Self {
        Self(bindings::rpc_unloading_guest_driver_v1F_07 {
            bInPMTransition: u8::from(level.is_power_transition()),
            bGc6Entering: 0,
            newLevel: level as u32,
            ..Zeroable::zeroed()
        })
    }
}

// SAFETY: Padding is explicit and will not contain uninitialized data.
unsafe impl AsBytes for UnloadingGuestDriver {}

// SAFETY: This struct only contains integer types for which all bit patterns
// are valid.
unsafe impl FromBytes for UnloadingGuestDriver {}

/// The host CPU architecture.
#[derive(Clone, Copy)]
enum HostArch {
    None = 0,
    X86_64 = 1,
    Ppc64le = 2,
    Arm = 3,
    Aarch64 = 4,
    Riscv64 = 5,
}

// TODO[FPRI]: This is a temporary solution to be replaced with the corresponding derive macros once
// they land.
impl TryFrom<u32> for HostArch {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::X86_64),
            2 => Ok(Self::Ppc64le),
            3 => Ok(Self::Arm),
            4 => Ok(Self::Aarch64),
            5 => Ok(Self::Riscv64),
            _ => Err(EINVAL),
        }
    }
}

impl From<HostArch> for u32 {
    fn from(value: HostArch) -> Self {
        value as u32
    }
}

impl HostArch {
    /// Returns the variant for the architecture this kernel is built for.
    fn host() -> Self {
        if cfg!(target_arch = "x86_64") {
            Self::X86_64
        } else if cfg!(target_arch = "aarch64") {
            Self::Aarch64
        } else if cfg!(all(target_arch = "powerpc64", target_endian = "little")) {
            Self::Ppc64le
        } else if cfg!(target_arch = "arm") {
            Self::Arm
        } else if cfg!(target_arch = "riscv64") {
            Self::Riscv64
        } else {
            Self::None
        }
    }
}

nvkv_encode! {
    /// A GSP registry entry.
    struct RegKey {
        key_name: Key<&'static [u8], 0x3070>,
        key_value: Key<u32, 0x3071>,
    }
}

impl RegKey {
    /// Creates a registry entry.
    ///
    /// GSP-RM counts the NUL terminator in the encoded name length.
    const fn new(key_name: &'static CStr, key_value: u32) -> Self {
        Self {
            key_name: Key::new(key_name.to_bytes_with_nul()),
            key_value: Key::new(key_value),
        }
    }
}

impl Encodable for KVVec<RegKey> {
    fn encode(&self, encoder: &mut Encoder) -> Result {
        for regkey in self {
            regkey.encode(encoder)?;
        }
        Ok(())
    }
}

bitfield! {
    /// SR-IOV virtual function BAR capability flags.
    struct VfFlags(u64) {
        /// VF BAR0 uses 64-bit addressing.
        0:0 bar0_is_64bit => bool;
        /// VF BAR1 uses 64-bit addressing.
        1:1 bar1_is_64bit => bool;
        /// VF BAR2 uses 64-bit addressing.
        2:2 bar2_is_64bit => bool;
    }
}

nvkv_encode! {
    /// SR-IOV virtual function information.
    struct VfInfo {
        total_vfs: Key<u32, 0x0080>,
        first_vf_offset: Key<u32, 0x0081>,
        flags: Key<VfFlags, 0x1003, u64>,
        first_bar0_address: Key<u64, 0x1050>,
        first_bar1_address: Key<u64, 0x1051>,
        first_bar2_address: Key<u64, 0x1052>,
    }
}

bitfield! {
    /// Packed PCI device and vendor IDs, as expected by GSP-RM.
    struct PciId(u32) {
        /// PCI device ID (or subsystem device ID).
        31:16 device;
        /// PCI vendor ID (or subsystem vendor ID).
        15:0 vendor;
    }
}

impl PciId {
    /// Returns the packed PCI device and vendor IDs of `dev`.
    fn device_id(dev: &pci::Device<device::Bound>) -> Self {
        Self::zeroed()
            .with_device(dev.device_id())
            .with_vendor(dev.vendor_id().as_raw())
    }

    /// Returns the packed PCI subsystem device and vendor IDs of `dev`.
    fn sub_device_id(dev: &pci::Device<device::Bound>) -> Self {
        Self::zeroed()
            .with_device(dev.subsystem_device_id())
            .with_vendor(dev.subsystem_vendor_id())
    }
}

nvkv_encode! {
    /// Payload of the `GSP_INIT` command.
    pub(crate) struct GspInitRequest {
        pci_device_id: Key<PciId, 0x0001, u32>,
        pci_sub_device_id: Key<PciId, 0x0002, u32>,
        pci_revision_id: Key<u32, 0x0003>,
        pci_config_mirror_base: Key<u32, 0x0010>,
        pci_config_mirror_size: Key<u32, 0x0011>,
        host_arch: Key<HostArch, 0x0070, u32>,
        host_os_type: Key<u32, 0x0071>,
        host_page_size: Key<u32, 0x0078>,
        gpu_phys_addr: Key<u64, 0x1010>,
        gpu_phys_fb_addr: Key<u64, 0x1011>,
        gpu_phys_inst_addr: Key<u64, 0x1012>,
        default_timeout_us_vgpu: Key<u32, 0x00a0>,
        default_timeout_us_graphics_mode: Key<u32, 0x00a1>,
        default_timeout_us_compute_mode: Key<u32, 0x00a2>,
        bus_device_func: Key<u64, 0x1020>,
        max_user_va: Key<u64, 0x1032>,
        sys_timer_offset_ns: Key<u64, 0x1040>,
        regkeys: KVVec<RegKey>,
        vf_info: Option<VfInfo>,
    }
}

bitfield! {
    /// A GPU's PCI location as GSP-RM reads it.
    ///
    /// The function is omitted on purpose.
    struct DomainBusDevice(u64) {
        /// PCI domain number.
        63:32 domain;
        /// PCI bus number.
        15:8 bus;
        /// PCI device number.
        ///
        /// Note: this field is larger than the equivalent one in [`pci::Bdf`]. This follows OpenRM.
        7:0 device;
    }
}

impl DomainBusDevice {
    /// Returns the PCI location of `dev`.
    fn new(dev: &pci::Device<device::Bound>) -> Self {
        let dev_id = dev.dev_id();

        Self::zeroed()
            .with_domain(dev.domain_nr())
            .with_bus(u8::from(dev_id.bus()))
            .with_device(u8::from(dev_id.device()))
    }
}

/// Registry entries sent to GSP-RM on every boot.
const REGISTRY_ENTRIES: [RegKey; 3] = [
    // Enables PCI secondary bus reset.
    RegKey::new(c"RMSecBusResetEnable", 1),
    // Makes GSP-RM preserve PCI configuration registers across any PCI reset.
    RegKey::new(c"RMForcePcieConfigSave", 1),
    // Lets GSP-RM boot when the PCI device id is absent from its product name database.
    RegKey::new(c"RMDevidCheckIgnore", 1),
];

impl GspInitRequest {
    /// Host OS type value identifying Unix/Linux systems.
    const HOST_OS_TYPE_UNIX: u32 = 1;

    // GPU timeout defaults in microseconds. All three values must be nonzero in GSP_INIT.
    const DEFAULT_TIMEOUT_US_VGPU: u32 = 1_800_000;
    const DEFAULT_TIMEOUT_US_GRAPHICS_MODE: u32 = 4_000_000;
    const DEFAULT_TIMEOUT_US_COMPUTE_MODE: u32 = 30_000_000;

    fn build_vf_info(dev: &pci::Device<device::Bound>, total_vfs: NonZero<u16>) -> Result<VfInfo> {
        let sriov = dev
            .config_space_extended()?
            .find_ext_capability::<pci::ExtSriovRegs>()?
            .ok_or(ENODEV)?;

        let mut vf_bars = sriov.vf_bars()?;
        let bar0 = vf_bars.next().ok_or(EINVAL)?;
        let bar1 = vf_bars.next().ok_or(EINVAL)?;
        let bar2 = vf_bars.next().ok_or(EINVAL)?;
        let flags = VfFlags::zeroed()
            .with_bar0_is_64bit(bar0.is_64bit)
            .with_bar1_is_64bit(bar1.is_64bit)
            .with_bar2_is_64bit(bar2.is_64bit);

        Ok(VfInfo {
            total_vfs: u32::from(total_vfs.get()).into(),
            first_vf_offset: u32::from(sriov.first_vf_offset()).into(),
            flags: flags.into(),
            first_bar0_address: bar0.address.into(),
            first_bar1_address: bar1.address.into(),
            first_bar2_address: bar2.address.into(),
        })
    }

    /// Creates the request for `dev`.
    ///
    /// The registry keys are [`REGISTRY_ENTRIES`], plus `RMSetSriovMode` if vGPU is enabled.
    ///
    /// # Errors
    ///
    /// - `ENOMEM` if the registry list cannot be allocated.
    /// - `ENODEV` if vGPU is enabled and the PCI SR-IOV capability is missing.
    /// - `EINVAL` if a PCI BAR resource cannot be queried.
    /// - `EINVAL` if vGPU is enabled and the extended configuration space, SR-IOV capability, or
    ///   VF BAR layout is invalid.
    pub(crate) fn new(
        dev: &pci::Device<device::Bound>,
        chipset: Chipset,
        sys_timer_offset_ns: u64,
        vgpu_state: VgpuState,
    ) -> Result<Self> {
        let mut regkeys = KVVec::new();
        for entry in REGISTRY_ENTRIES {
            regkeys.push(entry, GFP_KERNEL)?;
        }
        let vf_info = match vgpu_state {
            VgpuState::Enabled { total_vfs } => {
                regkeys.push(RegKey::new(c"RMSetSriovMode", 1), GFP_KERNEL)?;
                Some(Self::build_vf_info(dev, total_vfs)?)
            }
            VgpuState::Disabled => None,
        };

        let (pci_mirror_base, pci_mirror_size) = chipset
            .pci_config_mirror_range()
            .map_or((0, 0), |range| (range.start, range.end - range.start));

        Ok(Self {
            pci_device_id: PciId::device_id(dev).into(),
            pci_sub_device_id: PciId::sub_device_id(dev).into(),
            pci_revision_id: u32::from(dev.revision_id()).into(),
            pci_config_mirror_base: pci_mirror_base.into(),
            pci_config_mirror_size: pci_mirror_size.into(),
            host_arch: HostArch::host().into(),
            host_os_type: Self::HOST_OS_TYPE_UNIX.into(),
            host_page_size: cv!(page::PAGE_SIZE => u32).into(),
            gpu_phys_addr: dev
                .resource_start(GpuBar::Bar0.resource_index(dev)?)?
                .into(),
            gpu_phys_fb_addr: dev
                .resource_start(GpuBar::Bar1.resource_index(dev)?)?
                .into(),
            gpu_phys_inst_addr: dev
                .resource_start(GpuBar::Bar2.resource_index(dev)?)?
                .into(),
            default_timeout_us_vgpu: Self::DEFAULT_TIMEOUT_US_VGPU.into(),
            default_timeout_us_graphics_mode: Self::DEFAULT_TIMEOUT_US_GRAPHICS_MODE.into(),
            default_timeout_us_compute_mode: Self::DEFAULT_TIMEOUT_US_COMPUTE_MODE.into(),
            bus_device_func: u64::from(DomainBusDevice::new(dev)).into(),
            // TODO: use `TASK_SIZE_MAX` on x64, `TASK_SIZE_64` on ARM.
            max_user_va: ((1u64 << 47) - 4096).into(),
            sys_timer_offset_ns: sys_timer_offset_ns.into(),
            regkeys,
            vf_info,
        })
    }
}

// Decode:

// Should decode with UnknownKeyPolicy::Ignore.
nvkv_decode! {
    /// Schema for the `GSP_INIT` response.
    pub(crate) struct GspInitResponseSchema => GspInitResponse {
        gpu_name: TruncatingArray<u8, { GspStaticInfo::MAX_GPU_NAME_LEN }, 0x2000>,
        gpu_short_name: TruncatingArray<u8, { GspStaticInfo::MAX_GPU_NAME_LEN }, 0x2001>,
        gpu_gid: TruncatingArray<u8, { GspStaticInfo::GID_LEN }, 0x2002>,
        fb_regions: Accumulated<FbRegionSchema>,
        bar1_pde_base: Required<Key<u64, 0x1020>>,
        vmmu_segment_size: Key<u64, 0x1050>,
    }
}

/// Payload of the `GSP_INIT` response.
pub(crate) struct GspInitResponse {
    gpu_name: ArrayVec<u8, { GspStaticInfo::MAX_GPU_NAME_LEN }>,
    gpu_short_name: ArrayVec<u8, { GspStaticInfo::MAX_GPU_NAME_LEN }>,
    gpu_gid: ArrayVec<u8, { GspStaticInfo::GID_LEN }>,
    fb_regions: KVVec<FbRegion>,
    bar1_pde_base: u64,
    vmmu_segment_size: u64,
}

/// Copies `src` to the start of a zero-initialized array.
fn zero_padded_array<const N: usize>(src: &ArrayVec<u8, N>) -> [u8; N] {
    let mut dst = [0u8; N];
    // PANIC: `src.len()` never exceeds `N` per the invariant of `ArrayVec`.
    dst[..src.len()].copy_from_slice(src);
    dst
}

impl GspInitResponse {
    /// Tag of a general-purpose region. Regions with any other tag are reserved by GSP-RM for a
    /// specific use.
    const FB_REGION_TAG_NONE: u32 = 0;

    /// Returns the GPU name, zero-padded to [`GspStaticInfo::MAX_GPU_NAME_LEN`] bytes.
    pub(crate) fn gpu_name(&self) -> [u8; GspStaticInfo::MAX_GPU_NAME_LEN] {
        let mut name = zero_padded_array(&self.gpu_name);
        // Guarantee NUL termination.
        name[GspStaticInfo::MAX_GPU_NAME_LEN - 1] = 0;

        name
    }

    /// Returns the short GPU name, zero-padded to [`GspStaticInfo::MAX_GPU_NAME_LEN`] bytes.
    pub(crate) fn gpu_short_name(&self) -> [u8; GspStaticInfo::MAX_GPU_NAME_LEN] {
        let mut name = zero_padded_array(&self.gpu_short_name);
        // Guarantee NUL termination.
        name[GspStaticInfo::MAX_GPU_NAME_LEN - 1] = 0;

        name
    }

    /// Returns the SHA-1 based GPU identifier (GID), zero-padded to [`GspStaticInfo::GID_LEN`]
    /// bytes.
    pub(crate) fn gpu_gid(&self) -> [u8; GspStaticInfo::GID_LEN] {
        zero_padded_array(&self.gpu_gid)
    }

    /// Returns an iterator over the FB regions from which the driver may allocate: the
    /// general-purpose regions that are not protected and that support both compression and
    /// isochronous access.
    pub(crate) fn usable_fb_regions(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        self.fb_regions.iter().filter_map(|region| {
            if region.limit >= region.base
                && region.tag == Self::FB_REGION_TAG_NONE
                && !region.flags.protected()
                && region.flags.support_compressed()
                && region.flags.support_iso()
            {
                region.limit.checked_add(1).map(|end| region.base..end)
            } else {
                None
            }
        })
    }

    /// Returns the exclusive end of the FB physical address space, which covers all regions
    /// including the non-usable ones.
    ///
    /// Returns `None` if GSP-RM reported no region with a limit at or above its base.
    pub(crate) fn total_fb_end(&self) -> Option<u64> {
        self.fb_regions
            .iter()
            .filter(|region| region.limit >= region.base)
            .map(|region| region.limit)
            .max()?
            .checked_add(1)
    }

    /// Returns the BAR1 page directory entry base address.
    pub(crate) fn bar1_pde_base(&self) -> u64 {
        self.bar1_pde_base
    }
}

nvkv_decode! {
    /// Schema for one FB region of the `GSP_INIT` response.
    struct FbRegionSchema => FbRegion {
        base: Required<Key<u64, 0x1011>>,
        limit: Required<Key<u64, 0x1012>>,
        flags: Required<Key<FbRegionFlags, 0x0012, u32>>,
        tag: Required<Key<u32, 0x0013>>,
    }
}

bitfield! {
    /// FB region attribute flags.
    #[derive(Default)]
    struct FbRegionFlags(u32) {
        0:0 support_compressed => bool;
        1:1 support_iso => bool;
        2:2 protected => bool;
    }
}

/// One FB memory region.
struct FbRegion {
    base: u64,
    limit: u64,
    flags: FbRegionFlags,
    tag: u32,
}
