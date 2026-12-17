// SPDX-License-Identifier: GPL-2.0
// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.

//! GMC (GPU Management Controller) API commands.

use core::convert::Infallible;

use kernel::{
    device,
    pci,
    prelude::*,
    time::Delta, //
};

use crate::{
    gpu::Chipset,
    gsp::{
        cmdq::{
            gmc::{
                CommandToGsp,
                MessageFromGsp,
                GMC_MAX_PAYLOAD_SIZE, //
            },
            NoReply, //
        },
        commands::{
            GspStaticInfo,
            PowerStateLevel, //
        },
        fw::{
            commands::{
                GspInitRequest,
                GspInitResponseSchema,
                GspSuspendFlags, //
            },
            GmcCommandId, //
        },
        nvkv::{
            Decoder,
            Encodable,
            Encoder,
            Schema,
            UnknownKeyPolicy, //
        },
    },
    sbuffer::SBufferIter,
    vgpu::VgpuState, //
};

/// The `GSP_INIT` command, used to pass system information and registry keys to GSP-RM.
///
/// GSP-RM replies with the static GPU configuration once it has fully started.
pub(crate) struct GspInit {
    /// The NVKV-encoded request.
    payload: KVVec<u64>,
}

impl GspInit {
    /// Builds the request for `pdev`.
    ///
    /// # Errors
    ///
    /// - `ENOMEM` if the request or the encoder buffer cannot be allocated.
    ///
    /// Errors from [`GspInitRequest::new`] are propagated as-is.
    pub(crate) fn new(
        pdev: &pci::Device<device::Bound>,
        chipset: Chipset,
        sys_timer_offset_ns: u64,
        vgpu_state: VgpuState,
    ) -> Result<Self> {
        let mut encoder = Encoder::new();
        GspInitRequest::new(pdev, chipset, sys_timer_offset_ns, vgpu_state)?
            .encode(&mut encoder)?;

        Ok(Self {
            payload: encoder.finish(),
        })
    }

    /// Returns the encoded request as bytes.
    fn payload_bytes(&self) -> &[u8] {
        self.payload.as_bytes()
    }
}

impl CommandToGsp for GspInit {
    const COMMAND: GmcCommandId = GmcCommandId::GspInit;
    /// Largest reply that the driver accepts, in bytes.
    const MAX_REPLY_SIZE: u32 = cv!(GMC_MAX_PAYLOAD_SIZE);
    /// `GspInit` can take longer than 5 seconds to complete on some SKUs.
    const COMPLETION_TIMEOUT: Delta = Delta::from_secs(15);
    type Command = ();
    type Reply = GspStaticInfo;
    type InitError = Infallible;

    fn init(&self) -> impl Init<Self::Command, Self::InitError> {
        pin_init::init_zeroed()
    }

    fn variable_payload_len(&self) -> usize {
        self.payload_bytes().len()
    }

    fn init_variable_payload(
        &self,
        dst: &mut SBufferIter<core::array::IntoIter<&mut [u8], 2>>,
    ) -> Result {
        dst.write_all(self.payload_bytes())
    }
}

/// The `GSP_SUSPEND` command, which suspends GSP-RM.
///
/// GSP-RM sends no reply on the message queue. It reports the completed suspend in the GSP
/// falcon's `MAILBOX0` register instead.
pub(crate) struct GspSuspend {
    level: PowerStateLevel,
}

impl GspSuspend {
    /// Creates a `GSP_SUSPEND` command for the given [`PowerStateLevel`].
    pub(crate) fn new(level: PowerStateLevel) -> Self {
        Self { level }
    }
}

impl CommandToGsp for GspSuspend {
    const COMMAND: GmcCommandId = GmcCommandId::GspSuspend;
    type Command = u64;
    type Reply = NoReply;
    const MAX_REPLY_SIZE: u32 = 0;
    type InitError = Infallible;

    fn init(&self) -> impl Init<Self::Command, Self::InitError> {
        u64::from(GspSuspendFlags::from(self.level))
    }
}

impl MessageFromGsp for GspStaticInfo {
    type InitError = Error;

    /// Decodes the `GSP_INIT` reply, an NVKV stream, into the static configuration.
    ///
    /// # Errors
    ///
    /// - `EINVAL` if the payload is not a whole number of NVKV words, if the stream is malformed
    ///   or omits a required key, or if GSP-RM reported no framebuffer region.
    /// - `ENOMEM` if the words or the decoded regions cannot be allocated.
    fn read(payload: &mut SBufferIter<core::array::IntoIter<&[u8], 2>>) -> Result<Self> {
        let words = payload.flush_into_kvvec::<u64>(GFP_KERNEL)?;

        let decoder = Decoder::new(&words, UnknownKeyPolicy::Ignore);
        let mut schema = KBox::init(GspInitResponseSchema::init(), GFP_KERNEL)?;
        let reply = KBox::try_init(decoder.decode(&mut *schema)?, GFP_KERNEL)?;

        let mut usable_fb_regions = KVec::new();
        for region in reply.usable_fb_regions() {
            usable_fb_regions.push(region, GFP_KERNEL)?;
        }

        Ok(GspStaticInfo {
            gpu_name: reply.gpu_name(),
            gpu_short_name: reply.gpu_short_name(),
            gpu_gid: reply.gpu_gid(),
            bar1_pde_base: reply.bar1_pde_base(),
            usable_fb_regions,
            total_fb_end: reply.total_fb_end().ok_or(EINVAL)?,
        })
    }
}
