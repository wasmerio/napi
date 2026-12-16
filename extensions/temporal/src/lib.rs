//! Bundle temporal_capi and the C++ binding in the host's static archive.
use temporal_capi::time_zone::ffi::TimeZone;

// temporal_capi exposes zone conversion but not the system time zone.
#[unsafe(no_mangle)]
pub extern "C" fn napi_temporal_local_zone() -> TimeZone {
    temporal_rs::Temporal::local_now()
        .time_zone()
        .unwrap_or_else(|_| temporal_rs::TimeZone::utc())
        .into()
}

// Keep the existing Rust entry points available to rlib consumers.
unsafe extern "C" {
    /// Create a fresh namespace without changing the global object.
    ///
    /// # Safety
    /// Use a live environment on its owner thread, an active handle scope and a writable result.
    pub fn napi_temporal_create(
        env: napi_sys::napi_env,
        result: *mut napi_sys::napi_value,
    ) -> napi_sys::napi_status;

    /// Install lazy Temporal properties in the current realm.
    ///
    /// # Safety
    /// Use a live environment on its owner thread with an active handle scope.
    pub fn napi_temporal_install(env: napi_sys::napi_env) -> napi_sys::napi_status;
}
