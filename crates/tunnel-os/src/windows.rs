//! Windows: the Winsock Don't Fragment option, a high-resolution waitable
//! timer and the MMCSS task of [PROF-35].

use std::io;
use std::os::windows::io::AsRawSocket;
use std::ptr;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Networking::WinSock::{
    IP_DONTFRAGMENT, IPPROTO_IP, SOCKET, SOCKET_ERROR, setsockopt,
};
use windows_sys::Win32::System::Threading::{
    AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
    AvSetMmThreadPriority, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};

/// Sets the IPv4 Don't Fragment bit on every datagram that `socket` sends
/// (`IP_DONTFRAGMENT`, [WIRE-01]). UDP sockets on Windows send with DF
/// clear by default.
///
/// # Errors
///
/// The OS error.
pub fn set_dont_fragment(socket: &socket2::Socket) -> io::Result<()> {
    let value: i32 = 1;
    let handle = SOCKET::try_from(socket.as_raw_socket()).map_err(io::Error::other)?;
    let len = i32::try_from(size_of_val(&value)).map_err(io::Error::other)?;
    // SAFETY: the handle is an open socket that `socket` keeps open for the
    // whole call, and the option value is an `i32` on the stack, passed with
    // its exact size.
    let result = unsafe {
        setsockopt(
            handle,
            IPPROTO_IP,
            IP_DONTFRAGMENT,
            (&raw const value).cast(),
            len,
        )
    };
    if result == SOCKET_ERROR {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// A high-resolution waitable timer ([PROF-35]). Its waits end close to the
/// due time, where `std::thread::sleep` and `park_timeout` round up to whole
/// milliseconds and then to the system timer period, 15.6 ms by default.
/// Needs Windows 10 version 1803 or later.
#[derive(Debug)]
pub struct HighResolutionTimer(HANDLE);

// SAFETY: the handle names a kernel timer object, which any thread can use.
unsafe impl Send for HighResolutionTimer {}

impl HighResolutionTimer {
    /// Makes the timer.
    ///
    /// # Errors
    ///
    /// The OS error, for example on a Windows version before 10 1803.
    pub fn new() -> io::Result<Self> {
        // SAFETY: null security attributes and a null name are allowed, and
        // the flags and the access mask are constants of this function.
        let handle = unsafe {
            CreateWaitableTimerExW(
                ptr::null(),
                ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }

    /// Blocks the calling thread for `duration`.
    ///
    /// # Errors
    ///
    /// The OS error.
    pub fn sleep(&self, duration: Duration) -> io::Result<()> {
        // A negative due time is relative, in units of 100 ns.
        let due = i64::try_from(duration.as_nanos().div_ceil(100)).map_or(i64::MIN, |ticks| -ticks);
        // SAFETY: the handle is the timer that `self` owns, `due` lives for
        // the call, and with no completion routine the argument pointer is
        // never read.
        let set = unsafe { SetWaitableTimer(self.0, &raw const due, 0, None, ptr::null(), 0) };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle is the timer that `self` owns.
        match unsafe { WaitForSingleObject(self.0, INFINITE) } {
            WAIT_OBJECT_0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for HighResolutionTimer {
    fn drop(&mut self) {
        // SAFETY: the handle is the timer that `self` owns; it is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// The calling thread in the MMCSS task "Pro Audio" at
/// `AVRT_PRIORITY_CRITICAL` ([PROF-35]). Dropping it ends the task. It is
/// not `Send`: the task belongs to the thread that entered it.
#[derive(Debug)]
pub struct ProAudio(HANDLE);

impl ProAudio {
    /// Puts the calling thread in the task.
    ///
    /// # Errors
    ///
    /// The OS error: MMCSS refused the task or the priority.
    pub fn enter() -> io::Result<Self> {
        let task: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
        let mut index = 0;
        // SAFETY: `task` is a NUL-terminated UTF-16 string and `index` a
        // `u32`; both live for the call.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(task.as_ptr(), &raw mut index) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let task = Self(handle);
        // SAFETY: the handle comes from `AvSetMmThreadCharacteristicsW` on
        // this thread.
        if unsafe { AvSetMmThreadPriority(task.0, AVRT_PRIORITY_CRITICAL) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(task)
    }
}

impl Drop for ProAudio {
    fn drop(&mut self) {
        // SAFETY: the handle comes from `AvSetMmThreadCharacteristicsW`, and
        // `ProAudio` is not `Send`, so this runs on the thread that entered.
        unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// [PROF-35]: 50 sleeps of 200 µs take far less than 50 ticks of the
    /// default system timer (15.6 ms each), which a normal sleep would.
    #[test]
    fn high_resolution_timer_sleeps_below_the_timer_tick() {
        let timer = HighResolutionTimer::new().unwrap();
        let start = Instant::now();
        for _ in 0..50 {
            timer.sleep(Duration::from_micros(200)).unwrap();
        }
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(10), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
    }
}
