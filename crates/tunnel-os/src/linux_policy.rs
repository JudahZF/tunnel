//! Exact current-thread policy for one explicitly enabled private board diagnostic.

use std::io;
use std::mem::{size_of, zeroed};

use crate::DiagnosticThreadRole;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Policy {
    mask: u8,
    scheduler: libc::c_int,
    priority: libc::c_int,
}

const fn policy(role: DiagnosticThreadRole) -> Policy {
    match role {
        DiagnosticThreadRole::Output => Policy {
            mask: 1,
            scheduler: libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK,
            priority: 85,
        },
        DiagnosticThreadRole::Media => Policy {
            mask: 2,
            scheduler: libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK,
            priority: 80,
        },
        DiagnosticThreadRole::PreciseReader => Policy {
            mask: 1,
            scheduler: libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK,
            priority: 70,
        },
        DiagnosticThreadRole::Control | DiagnosticThreadRole::PtpReader => Policy {
            mask: 1,
            scheduler: libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK,
            priority: 90,
        },
        DiagnosticThreadRole::Ordinary => Policy {
            mask: 3,
            scheduler: libc::SCHED_OTHER,
            priority: 0,
        },
    }
}

pub(super) fn apply(role: DiagnosticThreadRole, enabled: bool) -> io::Result<()> {
    apply_when_enabled(role, enabled, set_current)
}

fn apply_when_enabled(
    role: DiagnosticThreadRole,
    enabled: bool,
    set: impl FnOnce(Policy) -> io::Result<()>,
) -> io::Result<()> {
    if enabled { set(policy(role)) } else { Ok(()) }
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
    fn role_policy_pins_the_control_group_to_cpu0_and_only_media_to_cpu1() {
        let fifo = libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK;
        assert_eq!(
            policy(DiagnosticThreadRole::Output),
            Policy {
                mask: 1,
                scheduler: fifo,
                priority: 85
            }
        );
        assert_eq!(
            policy(DiagnosticThreadRole::Media),
            Policy {
                mask: 2,
                scheduler: fifo,
                priority: 80
            }
        );
        assert_eq!(
            policy(DiagnosticThreadRole::PreciseReader),
            Policy {
                mask: 1,
                scheduler: fifo,
                priority: 70
            }
        );
        assert_eq!(
            policy(DiagnosticThreadRole::Control),
            Policy {
                mask: 1,
                scheduler: fifo,
                priority: 90
            }
        );
        assert_eq!(
            policy(DiagnosticThreadRole::PtpReader),
            Policy {
                mask: 1,
                scheduler: fifo,
                priority: 90
            }
        );
        assert_eq!(
            policy(DiagnosticThreadRole::Ordinary),
            Policy {
                mask: 3,
                scheduler: libc::SCHED_OTHER,
                priority: 0
            }
        );
    }

    #[test]
    fn disabled_profile_does_not_call_the_os_and_refusal_is_preserved() {
        apply_when_enabled(DiagnosticThreadRole::Output, false, |_| {
            panic!("disabled setter called")
        })
        .unwrap();
        let error = apply_when_enabled(DiagnosticThreadRole::Media, true, |request| {
            assert_eq!(request, policy(DiagnosticThreadRole::Media));
            Err(io::Error::from_raw_os_error(libc::EPERM))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }
}
