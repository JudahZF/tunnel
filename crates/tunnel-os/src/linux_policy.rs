//! Exact current-thread policy for one explicitly enabled private board diagnostic.

use std::io;
use std::mem::{size_of, zeroed};

use crate::{DiagnosticThreadRole, ZyboPlacement};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Policy {
    mask: u8,
    scheduler: libc::c_int,
    priority: libc::c_int,
}

const fn policy(placement: ZyboPlacement, role: DiagnosticThreadRole) -> Policy {
    const fn fifo(mask: u8, priority: libc::c_int) -> Policy {
        Policy {
            mask,
            scheduler: libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK,
            priority,
        }
    }
    match (placement, role) {
        (_, DiagnosticThreadRole::Ordinary) => Policy {
            mask: 3,
            scheduler: libc::SCHED_OTHER,
            priority: 0,
        },
        (ZyboPlacement::Clock90, DiagnosticThreadRole::Output) => fifo(1, 85),
        (ZyboPlacement::Clock90, DiagnosticThreadRole::Media) => fifo(2, 80),
        (ZyboPlacement::Clock90, DiagnosticThreadRole::PreciseReader) => fifo(1, 70),
        (
            ZyboPlacement::Clock90,
            DiagnosticThreadRole::Control | DiagnosticThreadRole::PtpReader,
        ) => fifo(1, 90),
        (ZyboPlacement::Frame, DiagnosticThreadRole::PtpReader) => fifo(1, 80),
        (ZyboPlacement::Frame, DiagnosticThreadRole::Control) => fifo(1, 40),
        (ZyboPlacement::Frame, DiagnosticThreadRole::PreciseReader) => fifo(2, 72),
        (ZyboPlacement::Frame, DiagnosticThreadRole::Media) => fifo(2, 70),
        (ZyboPlacement::Frame, DiagnosticThreadRole::Output) => fifo(1, 68),
    }
}

pub(super) fn apply(
    role: DiagnosticThreadRole,
    placement: ZyboPlacement,
    enabled: bool,
) -> io::Result<()> {
    apply_when_enabled(policy(placement, role), enabled, set_current)
}

fn apply_when_enabled(
    request: Policy,
    enabled: bool,
    set: impl FnOnce(Policy) -> io::Result<()>,
) -> io::Result<()> {
    if enabled { set(request) } else { Ok(()) }
}

fn set_current(request: Policy) -> io::Result<()> {
    // SAFETY: cpu_set_t is a plain C bitset for which zero is an empty set.
    let mut cpus: libc::cpu_set_t = unsafe { zeroed() };
    for cpu in 0..2 {
        if request.mask & (1 << cpu) != 0 {
            // SAFETY: CPUs0 and 1 are within cpu_set_t's fixed capacity.
            unsafe { libc::CPU_SET(cpu, &mut cpus) };
        }
    }
    // SAFETY: pid0 selects this thread; the initialized bitset lives for the call.
    if unsafe { libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &raw const cpus) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let param = libc::sched_param {
        sched_priority: request.priority,
    };
    // SAFETY: pid0 selects this thread; the policy and priority are fixed valid
    // combinations and param lives for the call. The syscall checks permission.
    if unsafe { libc::sched_setscheduler(0, request.scheduler, &raw const param) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: cpu_set_t and sched_param contain only plain C integer fields;
    // both initialized outputs live for their calls below.
    let (mut actual_cpus, mut actual_param): (libc::cpu_set_t, libc::sched_param) =
        unsafe { (zeroed(), zeroed()) };
    // SAFETY: pid0 selects this thread; actual_cpus is a valid writable output.
    if unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &raw mut actual_cpus) }
        != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pid0 selects this thread and takes no pointers.
    let actual_scheduler = unsafe { libc::sched_getscheduler(0) };
    if actual_scheduler == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pid0 selects this thread; actual_param is a valid writable output.
    if unsafe { libc::sched_getparam(0, &raw mut actual_param) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let capacity = usize::try_from(libc::CPU_SETSIZE).map_err(io::Error::other)?;
    for cpu in 0..capacity {
        let expected = cpu < 2 && request.mask & (1 << cpu) != 0;
        // SAFETY: cpu is bounded by the bitset capacity and actual_cpus is initialized.
        if unsafe { libc::CPU_ISSET(cpu, &actual_cpus) } != expected {
            return Err(io::Error::other(
                "diagnostic thread affinity readback differs",
            ));
        }
    }
    if actual_scheduler != request.scheduler || actual_param.sched_priority != request.priority {
        return Err(io::Error::other(
            "diagnostic thread scheduling readback differs",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock90_pins_the_control_group_to_cpu0_and_only_media_to_cpu1() {
        let fifo = libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK;
        let table = [
            (DiagnosticThreadRole::Output, 1, fifo, 85),
            (DiagnosticThreadRole::Media, 2, fifo, 80),
            (DiagnosticThreadRole::PreciseReader, 1, fifo, 70),
            (DiagnosticThreadRole::Control, 1, fifo, 90),
            (DiagnosticThreadRole::PtpReader, 1, fifo, 90),
            (DiagnosticThreadRole::Ordinary, 3, libc::SCHED_OTHER, 0),
        ];
        for (role, mask, scheduler, priority) in table {
            assert_eq!(
                policy(ZyboPlacement::Clock90, role),
                Policy {
                    mask,
                    scheduler,
                    priority
                },
                "{role:?}"
            );
        }
    }

    /// Plan H S5 after B0: NAPI 85 (outside) > PTP readers 80 > output 68 >
    /// control group 40 on CPU0; reader 72 > media 70 on CPU1. The output
    /// shares no channel with the control group, so no `sched_yield` pair.
    #[test]
    fn frame_placement_moves_the_media_chain_to_cpu1_below_ptp() {
        let fifo = libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK;
        let table = [
            (DiagnosticThreadRole::PtpReader, 1, fifo, 80),
            (DiagnosticThreadRole::Control, 1, fifo, 40),
            (DiagnosticThreadRole::PreciseReader, 2, fifo, 72),
            (DiagnosticThreadRole::Media, 2, fifo, 70),
            (DiagnosticThreadRole::Output, 1, fifo, 68),
            (DiagnosticThreadRole::Ordinary, 3, libc::SCHED_OTHER, 0),
        ];
        for (role, mask, scheduler, priority) in table {
            assert_eq!(
                policy(ZyboPlacement::Frame, role),
                Policy {
                    mask,
                    scheduler,
                    priority
                },
                "{role:?}"
            );
        }
    }

    #[test]
    fn disabled_profile_does_not_call_the_os_and_refusal_is_preserved() {
        let output = policy(ZyboPlacement::Clock90, DiagnosticThreadRole::Output);
        apply_when_enabled(output, false, |_| panic!("disabled setter called")).unwrap();
        let media = policy(ZyboPlacement::Frame, DiagnosticThreadRole::Media);
        let error = apply_when_enabled(media, true, |request| {
            assert_eq!(request, media);
            Err(io::Error::from_raw_os_error(libc::EPERM))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }
}
