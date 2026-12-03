//! Pure `#![no_std]` Tegra194 (`GV11B`, `0x150:0xb`) bring-up stage plan and
//! 40-bit sysmem BAR2/WPR validation.

use super::chip_arch::BootId;
use super::gv11b_fw::GV11B_POLICY;
use crate::mmu::bar2::{encode_bind, BindMode, Error as Bar2Error, InstanceLocation};
use crate::mmu::ramin::Aperture;

/// Tegra194 `GV11B` hardware DMA address width in bits.
pub const GV11B_DMA_BITS: u8 = 40;
/// 128 KiB alignment required for ACR WPR base and size.
pub const GV11B_WPR_ALIGN_BYTES: u64 = 128 * 1024;
/// Volta `VOLTA_USERMODE_A` (`0xc361`) BAR0 doorbell window offset.
pub const GV11B_USERMODE_BAR0_OFFSET: u32 = 0x81_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gv11bStage {
    Identify,
    DevinitVbios,
    Bar2SysmemBind,
    NvlinkRebar,
    Sec2Bootstrap,
    PmuAcrSysmemWpr,
    GrGoldenContext,
    FifoSysmemUserd,
    PlatformIrq,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    NoVbiosProm,
    NoNvlinkOrRebar,
    NoSec2Engine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageAction {
    Run,
    Skip(SkipReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BringupError {
    NotGv11b(u32),
    UnalignedBar2Instance,
    DmaOutOfRange,
    UnalignedWpr,
    EmptyWpr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv11bBringupInputs {
    pub boot0: u32,
    pub boot42: u32,
    pub bar2_inst_phys: u64,
    pub wpr_phys: u64,
    pub wpr_size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gv11bBringupPlan {
    pub boot_id: BootId,
    pub bar2_block_reg: u32,
    pub wpr_phys: u64,
    pub wpr_size: u64,
    pub dma_bits: u8,
    pub usermode_bar0: u32,
}

pub const ORDERED_STAGES: [Gv11bStage; 9] = [
    Gv11bStage::Identify,
    Gv11bStage::DevinitVbios,
    Gv11bStage::Bar2SysmemBind,
    Gv11bStage::NvlinkRebar,
    Gv11bStage::Sec2Bootstrap,
    Gv11bStage::PmuAcrSysmemWpr,
    Gv11bStage::GrGoldenContext,
    Gv11bStage::FifoSysmemUserd,
    Gv11bStage::PlatformIrq,
];

/// Returns whether a pre-GSP bring-up stage runs or skips on Xavier `GV11B`.
pub const fn stage_action(stage: Gv11bStage) -> StageAction {
    match stage {
        Gv11bStage::DevinitVbios if !GV11B_POLICY.has_vbios => {
            StageAction::Skip(SkipReason::NoVbiosProm)
        }
        Gv11bStage::NvlinkRebar if !GV11B_POLICY.has_nvlink && !GV11B_POLICY.has_rebar => {
            StageAction::Skip(SkipReason::NoNvlinkOrRebar)
        }
        Gv11bStage::Sec2Bootstrap if !GV11B_POLICY.has_sec2 => {
            StageAction::Skip(SkipReason::NoSec2Engine)
        }
        _ => StageAction::Run,
    }
}

/// Validates 128 KiB alignment and 40-bit DMA bounds for a sysmem ACR WPR carver.
pub const fn validate_sysmem_wpr(phys: u64, size: u64) -> Result<(), BringupError> {
    if size == 0 {
        return Err(BringupError::EmptyWpr);
    }
    if (phys & (GV11B_WPR_ALIGN_BYTES - 1)) != 0 || (size & (GV11B_WPR_ALIGN_BYTES - 1)) != 0 {
        return Err(BringupError::UnalignedWpr);
    }
    let Some(end) = phys.checked_add(size) else {
        return Err(BringupError::DmaOutOfRange);
    };
    if end > (1u64 << GV11B_DMA_BITS) {
        return Err(BringupError::DmaOutOfRange);
    }
    Ok(())
}

/// Builds a validated `GV11B` bring-up plan without touching hardware.
pub fn build_plan(inputs: &Gv11bBringupInputs) -> Result<Gv11bBringupPlan, BringupError> {
    let boot_id = BootId::decode(inputs.boot0, inputs.boot42);
    if (boot_id.architecture, boot_id.implementation) != (0x150, 0xb) {
        return Err(BringupError::NotGv11b(inputs.boot42));
    }
    let inst = InstanceLocation {
        address: inputs.bar2_inst_phys,
        aperture: Aperture::SystemCoherent,
    };
    let bar2_block_reg = encode_bind(BindMode::Virtual, Some(inst)).map_err(|err| match err {
        Bar2Error::InstanceAddress if (inputs.bar2_inst_phys & 4095) != 0 => {
            BringupError::UnalignedBar2Instance
        }
        _ => BringupError::DmaOutOfRange,
    })?;
    validate_sysmem_wpr(inputs.wpr_phys, inputs.wpr_size)?;
    Ok(Gv11bBringupPlan {
        boot_id,
        bar2_block_reg,
        wpr_phys: inputs.wpr_phys,
        wpr_size: inputs.wpr_size,
        dma_bits: GV11B_DMA_BITS,
        usermode_bar0: GV11B_USERMODE_BAR0_OFFSET,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmu::{self, Architecture, Protection, Pte};

    fn xavier_inputs() -> Gv11bBringupInputs {
        Gv11bBringupInputs {
            boot0: 0x15b0_00a2,
            boot42: 0x15b0_00a2,
            bar2_inst_phys: 0x1_0000_0000,
            wpr_phys: 0x2_0000_0000,
            wpr_size: 4 * 1024 * 1024,
        }
    }

    #[test]
    fn builds_valid_xavier_plan_and_checks_dma_parity() {
        let plan = build_plan(&xavier_inputs()).unwrap();
        assert_eq!(plan.boot_id.chip_id, 0x15b);
        assert_eq!(plan.bar2_block_reg, 0xe010_0000);
        assert_eq!(plan.dma_bits, 40);
        assert_eq!(plan.usermode_bar0, 0x81_0000);

        let max_page = (1u64 << GV11B_DMA_BITS) - mmu::K4;
        let ok_pte = Pte {
            address: max_page,
            aperture: mmu::Aperture::SystemCoherent,
            protection: Protection::ReadWrite,
            cached: true,
            access_counters_disabled: false,
        };
        assert!(mmu::encode_pte(Architecture::VoltaIntegrated, ok_pte, mmu::K4).is_ok());

        let oob_pte = Pte {
            address: 1u64 << GV11B_DMA_BITS,
            ..ok_pte
        };
        assert_eq!(
            mmu::encode_pte(Architecture::VoltaIntegrated, oob_pte, mmu::K4),
            Err(mmu::Error::AddressWidth)
        );
    }

    #[test]
    fn rejects_non_gv11b_and_invalid_sysmem_bounds() {
        let mut bad = xavier_inputs();
        bad.boot0 = 0x1400_00a1;
        bad.boot42 = 0x1400_00a1;
        assert_eq!(build_plan(&bad), Err(BringupError::NotGv11b(0x1400_00a1)));

        let mut bad = xavier_inputs();
        bad.bar2_inst_phys = 0x1004;
        assert_eq!(build_plan(&bad), Err(BringupError::UnalignedBar2Instance));

        let mut bad = xavier_inputs();
        bad.bar2_inst_phys = 1u64 << 40;
        assert_eq!(build_plan(&bad), Err(BringupError::DmaOutOfRange));

        let mut bad = xavier_inputs();
        bad.wpr_size = 0;
        assert_eq!(build_plan(&bad), Err(BringupError::EmptyWpr));

        let mut bad = xavier_inputs();
        bad.wpr_phys = 0x1_0000;
        assert_eq!(build_plan(&bad), Err(BringupError::UnalignedWpr));

        let mut bad = xavier_inputs();
        bad.wpr_phys = (1u64 << 40) - GV11B_WPR_ALIGN_BYTES;
        bad.wpr_size = GV11B_WPR_ALIGN_BYTES * 2;
        assert_eq!(build_plan(&bad), Err(BringupError::DmaOutOfRange));
    }

    #[test]
    fn ordered_stages_follow_gv11b_policy() {
        let actions: [StageAction; 9] = ORDERED_STAGES.map(stage_action);
        assert_eq!(
            actions,
            [
                StageAction::Run,
                StageAction::Skip(SkipReason::NoVbiosProm),
                StageAction::Run,
                StageAction::Skip(SkipReason::NoNvlinkOrRebar),
                StageAction::Skip(SkipReason::NoSec2Engine),
                StageAction::Run,
                StageAction::Run,
                StageAction::Run,
                StageAction::Run,
            ]
        );
    }
}
