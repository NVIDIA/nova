// SPDX-License-Identifier: GPL-2.0

use core::ops::Range;

use kernel::{
    dma::DmaMask,
    prelude::*, //
};

use crate::{
    driver::Bar0,
    gpu::{
        Architecture,
        Chipset, //
    },
};

mod gb100;
mod gh100;
mod tu102;

pub(crate) trait GpuHal {
    /// Waits for GFW_BOOT completion if required by this hardware family.
    fn wait_gfw_boot_completion(&self, bar: Bar0<'_>) -> Result;

    /// Returns the DMA mask for the current architecture.
    fn dma_mask(&self) -> DmaMask;

    /// Returns the address range of the PCI config mirror space, or [`None`] if
    /// the architecture does not use it.
    fn pci_config_mirror_range(&self) -> Option<Range<u32>>;
}

pub(super) fn gpu_hal(chipset: Chipset) -> &'static dyn GpuHal {
    match chipset.arch() {
        Architecture::Turing | Architecture::Ampere | Architecture::Ada => tu102::TU102_HAL,
        Architecture::Hopper | Architecture::BlackwellGB20x => gh100::GH100_HAL,
        Architecture::BlackwellGB10x => gb100::GB100_HAL,
    }
}
