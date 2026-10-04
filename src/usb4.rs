// Thunderbolt/USB4 debug tools
//
// Copyright (C) 2023, Intel Corporation
// Author: Mika Westerberg <mika.westerberg@linux.intel.com>

//!Constants used for dealing with the values returned from `debugfs` functions.

use crate::genmask_t;

pub(crate) const ROUTE_SHIFT: u32 = 8;

pub const TMU_RTR_CS_0_UCAP: u32 = 1 << 30;
pub const TMU_RTR_CS_0_FREQ_WINDOW_MASK: u32 = genmask_t!(u32, 26, 16);
pub const TMU_RTR_CS_0_FREQ_WINDOW_SHIFT: u32 = 16;

pub const TMU_RTR_CS_3_TS_PACKET_INTERVAL_SHIFT: u32 = 16;
pub const TMU_RTR_CS_3_TS_PACKET_INTERVAL_MASK: u32 = genmask_t!(u32, 31, 16);

pub const TMU_RTR_CS_15_FREQ_AVG_MASK: u32 = genmask_t!(u32, 5, 0);
pub const TMU_RTR_CS_15_DELAY_AVG_MASK: u32 = genmask_t!(u32, 11, 6);
pub const TMU_RTR_CS_15_DELAY_AVG_SHIFT: u32 = 6;
pub const TMU_RTR_CS_15_OFFSET_AVG_MASK: u32 = genmask_t!(u32, 17, 12);
pub const TMU_RTR_CS_15_OFFSET_AVG_SHIFT: u32 = 12;
pub const TMU_RTR_CS_15_ERROR_AVG_MASK: u32 = genmask_t!(u32, 23, 18);
pub const TMU_RTR_CS_15_ERROR_AVG_SHIFT: u32 = 18;

pub const TMU_RTR_CS_18_DELTA_AVG_MASK: u32 = genmask_t!(u32, 23, 16);
pub const TMU_RTR_CS_18_DELTA_AVG_SHIFT: u32 = 16;

pub const CAP_ID_VSEC: u16 = 5;

pub const ADP_CAP_ID_LANE: u16 = 1;
pub const ADP_CAP_ID_ADP: u16 = 4;
pub const ADP_CAP_ID_USB4: u16 = 6;

pub const ADP_CS_0: usize = 0x00;

pub const ADP_CS_2: usize = 0x02;
pub const ADP_CS_2_TYPE_MASK: u32 = genmask_t!(u32, 23, 0);
pub const ADP_CS_2_TYPE_INACTIVE: u32 = 0x000000;
pub const ADP_CS_2_TYPE_LANE: u32 = 0x000001;
pub const ADP_CS_2_TYPE_NHI: u32 = 0x000002;
pub const ADP_CS_2_TYPE_DP_IN: u32 = 0x0e0101;
pub const ADP_CS_2_TYPE_DP_OUT: u32 = 0x0e0102;
pub const ADP_CS_2_TYPE_PCIE_DOWN: u32 = 0x100101;
pub const ADP_CS_2_TYPE_PCIE_UP: u32 = 0x100102;
pub const ADP_CS_2_TYPE_USB3_GX_DOWN: u32 = 0x200101;
pub const ADP_CS_2_TYPE_USB3_GX_UP: u32 = 0x200102;
pub const ADP_CS_2_TYPE_USB3_GT_DOWN: u32 = 0x210101;
pub const ADP_CS_2_TYPE_USB3_GT_UP: u32 = 0x210102;

pub const LANE_ADP_CS_1: usize = 0x01;
pub const LANE_ADP_CS_1_ADAPTER_STATE_SHIFT: u32 = 26;
pub const LANE_ADP_CS_1_ADAPTER_STATE_MASK: u32 = genmask_t!(u32, 29, 26);
pub const LANE_ADP_CS_1_ADAPTER_STATE_DISABLED: u32 = 0x00;
pub const LANE_ADP_CS_1_ADAPTER_STATE_TRAINING: u32 = 0x01;
pub const LANE_ADP_CS_1_ADAPTER_STATE_CL0: u32 = 0x02;
pub const LANE_ADP_CS_1_ADAPTER_STATE_CL0S_TX: u32 = 0x03;
pub const LANE_ADP_CS_1_ADAPTER_STATE_CL0S_RX: u32 = 0x04;
pub const LANE_ADP_CS_1_ADAPTER_STATE_CL1: u32 = 0x05;
pub const LANE_ADP_CS_1_ADAPTER_STATE_CL2: u32 = 0x06;
pub const LANE_ADP_CS_1_ADAPTER_STATE_CLD: u32 = 0x07;

pub const TMU_ADP_CS_3_UDM: u32 = 1 << 29;
pub const TMU_ADP_CS_8_EUDM: u32 = 1 << 15;

pub const ADP_PCIE_CS_0_PE: u32 = 1 << 31;

pub const PATH_CS_0_OUT_HOP_MASK: u32 = genmask_t!(u32, 6, 0);
pub const PATH_CS_0_OUT_ADAPTER_MASK: u32 = genmask_t!(u32, 16, 11);
pub const PATH_CS_0_OUT_ADAPTER_SHIFT: u32 = 11;
pub const PATH_CS_0_VALID: u32 = 1 << 31;

pub mod margin {
    pub mod cap_0 {
        use crate::util;
        type RegBit<const BIT: u32> = util::RegBit<0, BIT>;
        type RegField<const LOW: u32, const HIGH: u32> = util::RegField<0, LOW, HIGH>;
        pub type ModesHW = RegBit<0>;
        pub type ModesSW = RegBit<1>;
        pub type MultiLane = RegBit<2>;
        pub type VoltageIndp = RegField<4, 3>;
        pub const VOLTAGE_INDP_MIN: u32 = 0;
        pub const VOLTAGE_INDP_EITHER: u32 = 1;
        pub const VOLTAGE_INDP_BOTH: u32 = 2;
        pub type Time = RegBit<5>;
        pub type VoltageSteps = RegField<12, 6>;
        pub type MaxVoltageOffset = RegField<18, 13>;
        pub type OptionalVoltage = RegBit<19>;
        pub type OptionalVoltageSteps = RegField<26, 20>;
        pub type ExtendedErrorCounter = RegBit<28>;
    }

    pub mod cap_1 {
        use crate::util;
        type RegBit<const BIT: u32> = util::RegBit<1, BIT>;
        type RegField<const LOW: u32, const HIGH: u32> = util::RegField<1, LOW, HIGH>;
        pub type MaxOptionalVoltageOffset = RegField<7, 0>;
        pub type TimeDestr = RegBit<8>;
        pub type TimeIndp = RegField<10, 9>;
        pub const TIME_INDP_MIN: u32 = 0;
        pub const TIME_INDP_EITHER: u32 = 1;
        pub const TIME_INDP_BOTH: u32 = 2;
        pub type TimeSteps = RegField<15, 11>;
        pub type TimeOffset = RegField<20, 16>;
        pub type MinBER = RegField<25, 21>;
        pub type MaxBER = RegField<30, 26>;
    }

    pub mod cap_2 {
        use crate::util;
        type RegBit<const BIT: u32> = util::RegBit<2, BIT>;
        type RegField<const LOW: u32, const HIGH: u32> = util::RegField<2, LOW, HIGH>;
        pub type ModesHW = RegBit<0>;
        pub type ModesSW = RegBit<1>;
        pub type Time = RegBit<2>;
        pub type MaxVoltageOffset = RegField<8, 3>;
        pub type VoltageSteps = RegField<15, 9>;
        pub type VoltageIndp = RegField<17, 16>;
        pub const VOLTAGE_INDP_MIN: u32 = 0;
        pub const VOLTAGE_INDP_BOTH: u32 = 1;
        pub type TimeIndp = RegField<19, 18>;
        pub const TIME_INDP_MIN: u32 = 0;
        pub const TIME_INDP_BOTH: u32 = 1;
    }

    pub mod hw_res_0 {
        use crate::util;
        type RegBit<const BIT: u32> = util::RegBit<0, BIT>;
        type RegField<const LOW: u32, const HIGH: u32> = util::RegField<0, LOW, HIGH>;
        pub type LaneSelect = RegField<2, 0>;
        pub type Time = RegBit<3>;
        pub type RHU = RegBit<4>;
        pub type OptionalVoltage = RegBit<10>;
    }

    pub mod hw_res_1 {
        use crate::util;
        type RegBit<const BIT: u32> = util::RegBit<1, BIT>;
        type RegField<const LOW: u32, const HIGH: u32> = util::RegField<1, LOW, HIGH>;
        pub type HighRightMarginRX0 = RegField<6, 0>;
        pub type HighRightExceedsRX0 = RegBit<7>;
        pub type LowLeftMarginRX0 = RegField<14, 8>;
        pub type LowLeftExceedsRX0 = RegBit<15>;
        pub type HighRightMarginRX1 = RegField<22, 16>;
        pub type HighRightExceedsRX1 = RegBit<23>;
        pub type LowLeftMarginRX1 = RegField<30, 24>;
        pub type LowLeftExceedsRX1 = RegBit<31>;
    }

    pub mod hw_res_2 {
        use crate::util;
        type RegBit<const BIT: u32> = util::RegBit<2, BIT>;
        type RegField<const LOW: u32, const HIGH: u32> = util::RegField<2, LOW, HIGH>;
        pub type HighRightMarginRX2 = RegField<6, 0>;
        pub type HighRightExceedsRX2 = RegBit<7>;
        pub type LowLeftMarginRX2 = RegField<14, 8>;
        pub type LowLeftExceedsRX2 = RegBit<15>;
    }

    pub mod sw_err {
        use crate::util;
        type RegField<const LOW: u32, const HIGH: u32> = util::RegField<1, LOW, HIGH>;
        pub type RX0 = RegField<3, 0>;
        pub type RX1 = RegField<7, 4>;
        pub type RX2 = RegField<11, 8>;
    }
}
