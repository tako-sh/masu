//! Wait for the macOS guest resolver to become usable after boot.
//!
//! Apple's Virtualization.framework NAT advertises an IPv4 DNS server over
//! DHCP that refuses queries on macOS 27, and only supplies the working IPv6
//! link-local resolver in a Router Advertisement several seconds later. Other
//! Linux environments keep their existing immediate failure behavior.

use std::{
    ffi::CString,
    path::Path,
    ptr,
    time::{Duration, Instant},
};

/// Bound the wait so an actually unreachable resolver still fails promptly.
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const MACOS_GUEST_MARKER: &str = "/etc/roka/macos-guest";

/// How a single numeric/name resolution attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    Ready,
    /// A definitive negative answer such as NXDOMAIN. Never retry this.
    NotFound,
    /// The resolver is not usable yet (for example, no reachable server).
    Temporary,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    NotFound,
    Failed,
    TimedOut,
}

impl std::fmt::Display for WaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound | Self::Failed => f.write_str("DNS lookup failed"),
            Self::TimedOut => write!(
                f,
                "DNS lookup failed after waiting {}s for network DNS",
                WAIT_TIMEOUT.as_secs()
            ),
        }
    }
}

impl std::error::Error for WaitError {}

/// Whether this is the macOS guest image that opts into readiness waiting.
pub fn enabled() -> bool {
    Path::new(MACOS_GUEST_MARKER).is_file()
}

/// Resolve a host, retrying only temporary resolver failures in the macOS
/// guest. Native Linux and cached/offline operations return immediately.
pub async fn wait_for_host(host: &str) -> Result<(), WaitError> {
    if !enabled() {
        return Ok(());
    }
    let host = host.to_owned();
    tokio::task::spawn_blocking(move || {
        wait_with(host.as_str(), WAIT_TIMEOUT, POLL_INTERVAL, lookup)
    })
    .await
    .map_err(|_| WaitError::Failed)?
}

/// Core loop, separated so tests can verify the retry and deadline behavior
/// deterministically without network access.
fn wait_with(
    host: &str,
    timeout: Duration,
    poll: Duration,
    mut lookup: impl FnMut(&str) -> Lookup,
) -> Result<(), WaitError> {
    let deadline = Instant::now() + timeout;
    loop {
        match lookup(host) {
            Lookup::Ready => return Ok(()),
            Lookup::NotFound => return Err(WaitError::NotFound),
            Lookup::Failed => return Err(WaitError::Failed),
            Lookup::Temporary => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(WaitError::TimedOut);
        }
        std::thread::sleep(poll.min(deadline - now));
    }
}

fn lookup(host: &str) -> Lookup {
    let Ok(host) = CString::new(host) else {
        return Lookup::NotFound;
    };
    // SAFETY: glibc/musl initialize addrinfo from the hints structure and
    // return an owned linked list that is released with freeaddrinfo.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_UNSPEC;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut result: *mut libc::addrinfo = ptr::null_mut();
    let rc = unsafe {
        libc::getaddrinfo(
            host.as_ptr(),
            ptr::null(),
            &hints,
            &mut result as *mut *mut libc::addrinfo,
        )
    };
    if rc == 0 {
        if !result.is_null() {
            unsafe { libc::freeaddrinfo(result) };
        }
        return Lookup::Ready;
    }
    if rc == libc::EAI_AGAIN {
        return Lookup::Temporary;
    }
    if rc == libc::EAI_NONAME || rc == libc::EAI_FAIL {
        return Lookup::NotFound;
    }
    if rc == libc::EAI_SYSTEM {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(
                libc::EAGAIN
                | libc::EINTR
                | libc::ENETUNREACH
                | libc::EHOSTUNREACH
                | libc::ENETDOWN,
            ) => Lookup::Temporary,
            _ => Lookup::Failed,
        };
    }
    Lookup::Failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn temporary_failures_retry_until_the_resolver_is_ready() {
        let attempts = AtomicUsize::new(0);
        let result = wait_with(
            "registry-1.docker.io",
            Duration::from_millis(500),
            Duration::from_millis(1),
            |_| match attempts.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => Lookup::Temporary,
                _ => Lookup::Ready,
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn negative_answers_do_not_retry() {
        let attempts = AtomicUsize::new(0);
        let result = wait_with(
            "missing.invalid",
            Duration::from_secs(5),
            Duration::from_millis(1),
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Lookup::NotFound
            },
        );
        assert_eq!(result, Err(WaitError::NotFound));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn temporary_failures_end_at_the_deadline() {
        let attempts = AtomicUsize::new(0);
        let result = wait_with(
            "unreachable.invalid",
            Duration::from_millis(20),
            Duration::from_millis(5),
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Lookup::Temporary
            },
        );
        assert_eq!(result, Err(WaitError::TimedOut));
        assert!(attempts.load(Ordering::SeqCst) >= 2);
        assert!(result.unwrap_err().to_string().contains("10s"));
    }

    #[test]
    fn non_temporary_failures_fail_immediately() {
        let attempts = AtomicUsize::new(0);
        let result = wait_with(
            "broken.invalid",
            Duration::from_secs(5),
            Duration::from_millis(1),
            |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Lookup::Failed
            },
        );
        assert_eq!(result, Err(WaitError::Failed));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
