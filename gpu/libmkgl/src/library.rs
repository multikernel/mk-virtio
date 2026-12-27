// SPDX-License-Identifier: Apache-2.0
//! Libraries that are loaded when they are needed
//!
//! So a host without a desktop needs no desktop's libraries, and nobody needs
//! their headers to build this.

use std::ffi::{c_void, CStr};
use std::io;
use std::ptr::NonNull;

pub type Symbol = NonNull<c_void>;

/// A struct with the functions of a library, which are what they are in C
#[macro_export]
macro_rules! library {
    ($(#[$meta:meta])* $vis:vis $name:ident {
        $(fn $f:ident($($t:ty),* $(,)?) $(-> $r:ty)?;)*
    }) => {
        $(#[$meta])*
        #[allow(non_snake_case)]
        $vis struct $name {
            $($vis $f: unsafe extern "C" fn($($t),*) $(-> $r)?,)*
        }

        impl $name {
            /// # Safety
            /// What @symbol finds must have the types given here
            $vis unsafe fn load(
                symbol: impl Fn(&std::ffi::CStr) -> Option<$crate::library::Symbol>,
            ) -> std::io::Result<$name> {
                Ok($name {
                    $($f: {
                        const NAME: &std::ffi::CStr = match std::ffi::CStr::from_bytes_with_nul(
                            concat!(stringify!($f), "\0").as_bytes(),
                        ) {
                            Ok(name) => name,
                            Err(_) => unreachable!(),
                        };
                        let missing = || {
                            std::io::Error::other(concat!("there is no ", stringify!($f), "()"))
                        };
                        let f = symbol(NAME).ok_or_else(missing)?;
                        std::mem::transmute::<
                            $crate::library::Symbol,
                            unsafe extern "C" fn($($t),*) $(-> $r)?,
                        >(f)
                    },)*
                })
            }
        }
    };
}

/// Finds the functions of a library, which stays loaded
pub fn open(file: &CStr) -> io::Result<impl Fn(&CStr) -> Option<Symbol>> {
    // SAFETY: the libraries we ask for may be loaded at any time
    let handle = unsafe { libc::dlopen(file.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    let handle = NonNull::new(handle).ok_or_else(|| {
        // SAFETY: it has just failed, so there is a message
        let error = unsafe { CStr::from_ptr(libc::dlerror()) };
        io::Error::other(error.to_string_lossy())
    })?;
    // SAFETY: the handle is never closed
    Ok(move |name: &CStr| NonNull::new(unsafe { libc::dlsym(handle.as_ptr(), name.as_ptr()) }))
}
