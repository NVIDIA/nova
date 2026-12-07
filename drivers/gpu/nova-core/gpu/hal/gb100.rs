// SPDX-License-Identifier: GPL-2.0
// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.

use core::ops::Range;

use kernel::{
    dma::DmaMask,
    prelude::*, //
};

use crate::driver::Bar0;

use super::{
    gh100::GH100_HAL,
    GpuHal, //
};

struct Gb100;

impl GpuHal for Gb100 {
    fn wait_gfw_boot_completion(&self, bar: Bar0<'_>) -> Result {
        GH100_HAL.wait_gfw_boot_completion(bar)
    }

    fn dma_mask(&self) -> DmaMask {
        GH100_HAL.dma_mask()
    }

    fn pci_config_mirror_range(&self) -> Option<Range<u32>> {
        // GB10x do not use the PCI config mirror range.
        None
    }
}

const GB100: Gb100 = Gb100;
pub(super) const GB100_HAL: &dyn GpuHal = &GB100;
