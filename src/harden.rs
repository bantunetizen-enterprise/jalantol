//! Keeps keys out of places they could be read back from: memory that was
//! freed, crash dumps, and other programs of the same account.

use std::{fmt, ops::Deref};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// An access key. Its memory is wiped when it is dropped, it never shows up in
/// debug output, and it is compared in constant time.
///
/// Copies made by other libraries while a request is built are not covered.
#[derive(Clone)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    /// True if `other` is this key, taking as long for a near miss as for a far one.
    pub fn is(&self, other: &str) -> bool {
        self.0.as_bytes().ct_eq(other.as_bytes()).into()
    }
}
impl From<String> for Secret {
    fn from(key: String) -> Self {
        Self(Zeroizing::new(key))
    }
}
impl From<&str> for Secret {
    fn from(key: &str) -> Self {
        key.to_owned().into()
    }
}
impl Deref for Secret {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// Keeps this process's memory out of crash dumps. Call it first in `main`.
pub fn no_crash_dumps() {
    #[cfg(unix)]
    {
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: setrlimit only reads the struct passed by reference.
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) };
    }
    // Ubuntu's apport receives crashes through a pipe, which ignores the limit
    // above. This also hides /proc/PID/environ, where JALANTOL_TOKEN would be,
    // and stops other programs of this account from attaching.
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_DUMPABLE takes one integer and touches no memory.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong, 0, 0, 0)
    };
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::ErrorReporting::{
            WER_FAULT_REPORTING_FLAG_NOHEAP, WerSetFlags,
        };
        // SAFETY: takes a flag by value; crash reports then leave the heap out.
        unsafe { WerSetFlags(WER_FAULT_REPORTING_FLAG_NOHEAP) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_compare_and_stay_out_of_debug_output() {
        let key = Secret::from("fedcba0987654321fedcba0987654321");
        assert!(key.is("fedcba0987654321fedcba0987654321"));
        assert!(!key.is("fedcba0987654321fedcba0987654320"));
        assert!(!key.is("") && !key.is("fedcba0987654321"));
        assert!(!format!("{key:?}").contains("fedc"));
    }
}
