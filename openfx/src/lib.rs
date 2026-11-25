// SPDX-License-Identifier: GPL-3.0-or-later
extern crate ofx;

use ofx::*;

mod gyroflow;
mod fuscript;
mod drt_sizing;
mod drt_state;
mod jianying_protocol;
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod jianying_autoload;
mod pending_host_values;
#[cfg(target_os = "windows")]
mod module_lifetime;

// Report the compiled sampling selection without initializing a host or GPU.
#[unsafe(no_mangle)]
pub extern "C" fn gyroflow_ofx_fragment_sampling_policy_v1() -> u32 {
    u32::from(cfg!(feature = "integer-fragment-sampling"))
}

// Query linked-core features without creating a host or GPU.
#[unsafe(no_mangle)]
pub extern "C" fn gyroflow_ofx_core_capabilities_v1() -> i32 {
    gyroflow_plugin_base::KernelParamsFlags::all().bits()
}

/// Forward a warning from the macOS Jianying wrapper to the existing plugin logger.
///
/// # Safety
/// A non-null message must point to a valid, NUL-terminated string for this call.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gyroflow_ofx_log_warn_v1(message: *const std::ffi::c_char) {
    if message.is_null() { return; }
    let text = unsafe { std::ffi::CStr::from_ptr(message) }.to_string_lossy();
    log::warn!(target: "jianying_ofx", "wrapper: {text}");
}

register_modules!(gyroflow);
