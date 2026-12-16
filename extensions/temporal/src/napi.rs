//! The only engine boundary. No persistent napi_values or environment globals.
use crate::{Output, Value, dispatch};
use napi_sys::*;
use std::ffi::{CStr, CString, c_void};
use std::ptr::{null, null_mut};
use temporal_rs::{TemporalError, error::ErrorKind};

#[derive(Debug)]
pub enum Error {
    Napi(napi_status),
    Temporal(TemporalError),
}

impl From<TemporalError> for Error {
    fn from(error: TemporalError) -> Self {
        Self::Temporal(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn check(status: napi_status) -> Result<()> {
    match status {
        Status::napi_ok => Ok(()),
        _ => Err(Error::Napi(status)),
    }
}

// Handles only live for the duration of a single synchronous callback.
#[derive(Clone, Copy)]
pub struct Js {
    env: napi_env,
    raw: napi_value,
}

impl Js {
    pub fn is_undefined(self) -> Result<bool> {
        let mut ty = 0;
        check(unsafe { napi_typeof(self.env, self.raw, &mut ty) })?;
        Ok(ty == ValueType::napi_undefined)
    }

    pub fn field(self, name: &CStr) -> Result<Option<Self>> {
        let mut raw = null_mut();
        check(unsafe { napi_get_named_property(self.env, self.raw, name.as_ptr(), &mut raw) })?;
        let value = Js { env: self.env, raw };
        Ok((!value.is_undefined()?).then_some(value))
    }

    pub fn string(self) -> Result<String> {
        let mut len = 0;
        check(unsafe { napi_get_value_string_utf8(self.env, self.raw, null_mut(), 0, &mut len) })?;
        let mut bytes = vec![0; len + 1];
        check(unsafe {
            napi_get_value_string_utf8(
                self.env,
                self.raw,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                &mut len,
            )
        })?;
        bytes.truncate(len);
        String::from_utf8(bytes).map_err(|_| TemporalError::range().into())
    }

    pub fn number(self) -> Result<f64> {
        let mut number = 0.;
        check(unsafe { napi_get_value_double(self.env, self.raw, &mut number) })?;
        Ok(number)
    }

    pub fn nanos(self) -> Result<i128> {
        let mut words = [0u64; 2];
        let mut count = words.len();
        let mut sign = 0;
        check(unsafe {
            napi_get_value_bigint_words(
                self.env,
                self.raw,
                &mut sign,
                &mut count,
                words.as_mut_ptr(),
            )
        })?;
        if count > 2 || words[1] > i64::MAX as u64 {
            return Err(TemporalError::range()
                .with_message("Epoch nanoseconds out of range")
                .into());
        }
        let magnitude = (i128::from(words[1]) << 64) | i128::from(words[0]);
        Ok(if sign == 0 { magnitude } else { -magnitude })
    }

    // Only the private slots of the bootstrap's call protocol may be
    // decoded as pointers. User-supplied fields, options and strings never are.
    unsafe fn slot(&self) -> Result<Option<&Value>> {
        if self.is_undefined()? {
            return Ok(None);
        }
        let mut ptr = null_mut();
        let mut len = 0;
        check(unsafe { napi_get_arraybuffer_info(self.env, self.raw, &mut ptr, &mut len) })?;
        if ptr.is_null() || len != 1 {
            return Err(TemporalError::r#type()
                .with_message("Temporal value has been released")
                .into());
        }
        // The private slot contains only a buffer created by store(). argv
        // roots its backing allocation until this synchronous call returns.
        Ok(Some(unsafe { &(*ptr.cast::<Slot>()).value }))
    }
}

// Both providers allow JS in teardown finalizers. An ordinary napi_external
// would still return the freed pointer to a later finalizer. External buffers
// are detached *before* finalization, so slot() can safely reject a late read.
// Only the first byte backs the private buffer. The Rust value is never part
// of its byte range. repr(C) keeps that first byte at the allocation address.
#[repr(C)]
struct Slot {
    owned: u8,
    value: Value,
}

unsafe extern "C" fn finalize(_: napi_env, data: *mut c_void, _: *mut c_void) {
    let ptr = data.cast::<Slot>();
    // A provider may dispose of its temporary buffer synchronously on
    // failure. Ownership transfers only after the handle was created.
    if unsafe { (*ptr).owned } != 0 {
        drop(unsafe { Box::from_raw(ptr) });
    }
}

unsafe fn store(env: napi_env, value: Value, raw: &mut napi_value) -> napi_status {
    let ptr = Box::into_raw(Box::new(Slot { owned: 0, value }));
    let status = unsafe {
        napi_create_external_arraybuffer(env, ptr.cast(), 1, Some(finalize), null_mut(), raw)
    };
    if status == Status::napi_ok {
        unsafe { (*ptr).owned = 1 };
    } else {
        drop(unsafe { Box::from_raw(ptr) });
    }
    status
}

fn to_js(env: napi_env, output: Output) -> Result<napi_value> {
    let mut raw = null_mut();
    // SAFETY: env is live and all input buffers live through their N-API calls.
    unsafe {
        check(match output {
            Output::Undefined => napi_get_undefined(env, &mut raw),
            Output::Null => napi_get_null(env, &mut raw),
            Output::Boolean(b) => napi_get_boolean(env, b, &mut raw),
            Output::Number(n) => napi_create_double(env, n, &mut raw),
            Output::String(s) => napi_create_string_utf8(env, s.as_ptr().cast(), s.len(), &mut raw),
            Output::Nanos(n) => {
                let abs = n.unsigned_abs();
                let words = [abs as u64, (abs >> 64) as u64];
                napi_create_bigint_words(env, (n < 0).into(), words.len(), words.as_ptr(), &mut raw)
            }
            Output::Object(value) => store(env, value, &mut raw),
        })?;
    }
    Ok(raw)
}

unsafe extern "C" fn invoke(env: napi_env, info: napi_callback_info) -> napi_value {
    // Never unwind through a C callback, including on an upstream assertion.
    let result = std::panic::catch_unwind(|| -> Result<_> {
        let mut args = [null_mut(); 6];
        let mut count = args.len();
        check(unsafe {
            napi_get_cb_info(
                env,
                info,
                &mut count,
                args.as_mut_ptr(),
                null_mut(),
                null_mut(),
            )
        })?;
        if count != args.len() || args.iter().any(|arg| arg.is_null()) {
            return Err(Error::Napi(Status::napi_invalid_arg));
        }
        let [op, receiver, operand, input, options, relative] = args.map(|raw| Js { env, raw });
        // SAFETY: invoke is captured by the factory and never exported. Only
        // the factory's private fields can supply the external arguments.
        let output = dispatch(
            &op.string()?,
            unsafe { receiver.slot()? },
            unsafe { operand.slot()? },
            input,
            options,
            unsafe { relative.slot()? },
        )?;
        to_js(env, output)
    });
    let error = match result {
        Ok(Ok(value)) => return value,
        Ok(Err(Error::Napi(Status::napi_pending_exception))) => return null_mut(),
        Ok(Err(Error::Napi(_))) => TemporalError::general("Temporal N-API call failed"),
        Ok(Err(Error::Temporal(error))) => error,
        Err(_) => TemporalError::general("Temporal operation failed"),
    };
    let throw = match error.kind() {
        ErrorKind::Type => napi_throw_type_error,
        ErrorKind::Range | ErrorKind::Syntax => napi_throw_range_error,
        _ => napi_throw_error,
    };
    let message = CString::new(error.into_message()).unwrap_or_default();
    unsafe { throw(env, null(), message.as_ptr()) };
    null_mut()
}

fn create(env: napi_env, install: bool, result: *mut napi_value) -> napi_status {
    if env.is_null() || result.is_null() {
        return Status::napi_invalid_arg;
    }
    // The factory is constant source. Pass the callback as an argument so
    // there is no global bootstrap property, even during installation.
    const SOURCE: &str = include_str!("temporal.js");
    let run = || -> Result<()> {
        let mut source = null_mut();
        let mut factory = null_mut();
        let mut native = null_mut();
        let mut global = null_mut();
        let mut flag = null_mut();
        unsafe {
            check(napi_create_string_utf8(
                env,
                SOURCE.as_ptr().cast(),
                SOURCE.len(),
                &mut source,
            ))?;
            check(napi_run_script(env, source, &mut factory))?;
            check(napi_create_function(
                env,
                c"temporal".as_ptr(),
                c"temporal".count_bytes(),
                Some(invoke),
                null_mut(),
                &mut native,
            ))?;
            check(napi_get_global(env, &mut global))?;
            check(napi_get_boolean(env, install, &mut flag))?;
            let args = [native, flag];
            check(napi_call_function(
                env,
                global,
                factory,
                args.len(),
                args.as_ptr(),
                result,
            ))
        }
    };
    match run() {
        Ok(()) => Status::napi_ok,
        Err(Error::Napi(status)) => status,
        Err(Error::Temporal(_)) => Status::napi_generic_failure,
    }
}

/// Create a fresh Temporal namespace without changing the current realm.
///
/// # Safety
/// Use a live env on its owner thread, an active handle scope, and a writable result.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_temporal_create(
    env: napi_env,
    result: *mut napi_value,
) -> napi_status {
    create(env, false, result)
}

/// Install the extension in the current realm if Temporal is absent.
///
/// # Safety
/// Use a live env on its owner thread with an active handle scope.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_temporal_install(env: napi_env) -> napi_status {
    create(env, true, &mut null_mut())
}
