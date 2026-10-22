//! The clock data set of the Tunnel profile and the data set comparison of
//! the BMCA (02 section 5, IEEE 1588-2019 clause 9.3.4).

use tunnel_types::{ClockRole, DeviceId, LatencyClass};

/// clockClass of a master-capable device (02 section 5).
pub const CLOCK_CLASS_MASTER_CAPABLE: u8 = 248;
/// clockClass of a device that is not master-capable: slaveOnly.
pub const CLOCK_CLASS_SLAVE_ONLY: u8 = 255;
/// clockAccuracy of a hardware-class device (`0x22`, within 250 ns).
pub const CLOCK_ACCURACY_HARDWARE: u8 = 0x22;
/// clockAccuracy of a host-class device (`0x27`, within 100 µs).
pub const CLOCK_ACCURACY_HOST: u8 = 0x27;
/// clockAccuracy of a device that is not master-capable (`0xFE`, unknown).
pub const CLOCK_ACCURACY_UNKNOWN: u8 = 0xFE;
/// offsetScaledLogVariance of every Tunnel device (`0xFFFF`, not computed).
pub const OFFSET_SCALED_LOG_VARIANCE: u16 = 0xFFFF;
/// timeSource of every Tunnel Announce: `INTERNAL_OSCILLATOR` (02 section 4).
pub const TIME_SOURCE_INTERNAL_OSCILLATOR: u8 = 0xA0;

/// IEEE 1588 `ClockQuality`, as `grandmasterClockQuality` carries it.
///
/// `Ord` is the BMCA order: lower is better. Fields compare in declaration
/// order: clockClass, clockAccuracy, offsetScaledLogVariance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClockQuality {
    /// clockClass.
    pub clock_class: u8,
    /// clockAccuracy.
    pub clock_accuracy: u8,
    /// offsetScaledLogVariance.
    pub offset_scaled_log_variance: u16,
}

impl ClockQuality {
    /// Returns the clock quality of a Tunnel device. Implements [TIME-16]:
    /// clockClass 248 and clockAccuracy `0x22` (hardware) or `0x27` (host)
    /// for a master-capable device; clockClass 255 and clockAccuracy `0xFE`
    /// for a device that is not master-capable.
    pub const fn tunnel(class: LatencyClass, master_capable: bool) -> Self {
        let (clock_class, clock_accuracy) = match (master_capable, class) {
            (false, _) => (CLOCK_CLASS_SLAVE_ONLY, CLOCK_ACCURACY_UNKNOWN),
            (true, LatencyClass::Hardware) => (CLOCK_CLASS_MASTER_CAPABLE, CLOCK_ACCURACY_HARDWARE),
            (true, LatencyClass::Host) => (CLOCK_CLASS_MASTER_CAPABLE, CLOCK_ACCURACY_HOST),
        };
        Self {
            clock_class,
            clock_accuracy,
            offset_scaled_log_variance: OFFSET_SCALED_LOG_VARIANCE,
        }
    }
}

/// The data set that the BMCA compares: the grandmaster fields of an
/// Announce, or a device's own default data set.
///
/// `Ord` is the data set comparison of IEEE 1588 clause 9.3.4 as 02 section
/// 5 states it: priority1, then clockClass, then clockAccuracy, then
/// offsetScaledLogVariance, then priority2, then clockIdentity (unsigned
/// byte order). Lower is better, so `a < b` means `a` wins.
///
/// The clause 9.3.4 steps for equal grandmaster identities (stepsRemoved,
/// sender and receiver port) never decide in the Tunnel profile: every valid
/// Tunnel Announce has stepsRemoved 0 and comes from the grandmaster itself
/// ([TIME-22] check 6), and one grandmaster seen on two ports is one
/// candidate ([AB-18]). The open profile also keeps one candidate per
/// grandmaster: on a working network one port relays it to a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClockDataSet {
    /// grandmasterPriority1: the role (02 section 5).
    pub priority1: u8,
    /// grandmasterClockQuality.
    pub quality: ClockQuality,
    /// grandmasterPriority2: the stored fallback priority.
    pub priority2: u8,
    /// grandmasterIdentity: the device ID.
    pub identity: DeviceId,
}

impl ClockDataSet {
    /// Returns the own data set of a Tunnel device. Implements [TIME-16]
    /// and the last rule of [TIME-19]: a device that is not master-capable
    /// always uses priority1 255.
    pub const fn tunnel(
        identity: DeviceId,
        class: LatencyClass,
        master_capable: bool,
        role: ClockRole,
    ) -> Self {
        Self {
            priority1: if master_capable {
                role.priority1
            } else {
                ClockRole::PRIORITY1_NOT_MASTER_CAPABLE
            },
            quality: ClockQuality::tunnel(class, master_capable),
            priority2: role.priority2,
            identity,
        }
    }
}

/// Returns whether a device may take `priority1` from a transaction.
/// Implements [TIME-17]: a master-capable device accepts 1, 2 and 128; a
/// device that is not master-capable accepts only 255. Any priority2 is
/// valid. A Stage that fails this check gets `CAPABILITY`.
pub const fn accepts_priority1(master_capable: bool, priority1: u8) -> bool {
    if master_capable {
        matches!(
            priority1,
            ClockRole::PRIORITY1_MASTER
                | ClockRole::PRIORITY1_BACKUP
                | ClockRole::PRIORITY1_MASTER_CAPABLE
        )
    } else {
        priority1 == ClockRole::PRIORITY1_NOT_MASTER_CAPABLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data_set(class: LatencyClass, priority1: u8, priority2: u8, last: u8) -> ClockDataSet {
        ClockDataSet::tunnel(
            DeviceId([2, 0, 0, 0xff, 0xfe, 0, 0, last]),
            class,
            true,
            ClockRole {
                priority1,
                priority2,
            },
        )
    }

    /// 02 section 5: BMCA compares priority1, then the clock quality, then
    /// priority2, then the device ID, lower wins.
    #[test]
    fn comparison_order_of_section_5() {
        use LatencyClass::{Hardware, Host};

        // priority1 beats every later field: a host master beats a hardware backup.
        assert!(data_set(Host, 1, 255, 9) < data_set(Hardware, 2, 0, 1));
        // With no master or backup, hardware class beats host class.
        assert!(data_set(Hardware, 128, 255, 9) < data_set(Host, 128, 0, 1));
        // Then the lower priority2.
        assert!(data_set(Hardware, 128, 10, 9) < data_set(Hardware, 128, 11, 1));
        // Then the lower device ID.
        assert!(data_set(Hardware, 128, 128, 1) < data_set(Hardware, 128, 128, 2));
        // A slaveOnly device loses to every master-capable device.
        let slave_only = ClockDataSet::tunnel(
            DeviceId([0; 8]),
            Hardware,
            false,
            ClockRole {
                priority1: 1,
                priority2: 0,
            },
        );
        assert_eq!(
            slave_only.priority1,
            ClockRole::PRIORITY1_NOT_MASTER_CAPABLE
        );
        assert!(data_set(Host, 128, 255, 9) < slave_only);
    }

    #[test]
    fn priority1_values_of_time_17() {
        for priority1 in 0..=u8::MAX {
            assert_eq!(
                accepts_priority1(true, priority1),
                matches!(priority1, 1 | 2 | 128)
            );
            assert_eq!(accepts_priority1(false, priority1), priority1 == 255);
        }
    }
}
