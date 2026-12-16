//! The only engine boundary. No persistent napi_values or environment globals.
use crate::{Output, Value, bindings};
use napi_sys::*;
use std::ffi::{CStr, CString, c_void};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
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
        Ok(self.ty()? == ValueType::napi_undefined)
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

    fn out(self, call: impl FnOnce(*mut napi_value) -> napi_status) -> Result<Js> {
        let mut raw = null_mut();
        check(call(&mut raw))?;
        if raw.is_null() {
            return Err(Error::Napi(Status::napi_generic_failure));
        }
        Ok(Js { env: self.env, raw })
    }

    pub fn ty(self) -> Result<i32> {
        let mut ty = 0;
        check(unsafe { napi_typeof(self.env, self.raw, &mut ty) })?;
        Ok(ty)
    }
    pub fn object(self) -> Result<bool> {
        Ok(matches!(
            self.ty()?,
            ValueType::napi_object | ValueType::napi_function
        ))
    }
    pub fn get(self, name: &str) -> Result<Js> {
        let name = CString::new(name).map_err(|_| crate::invalid())?;
        self.out(|out| unsafe { napi_get_named_property(self.env, self.raw, name.as_ptr(), out) })
    }
    pub fn symbol(self, key: Js) -> Result<Js> {
        self.out(|out| unsafe { napi_get_property(self.env, self.raw, key.raw, out) })
    }
    pub fn set(self, name: &str, value: Js) -> Result<()> {
        let name = CString::new(name).map_err(|_| crate::invalid())?;
        check(unsafe { napi_set_named_property(self.env, self.raw, name.as_ptr(), value.raw) })
    }
    pub fn call<const N: usize>(self, receiver: Js, args: &[Js; N]) -> Result<Js> {
        let args = args.map(|v| v.raw);
        self.out(|out| unsafe {
            napi_call_function(
                self.env,
                receiver.raw,
                self.raw,
                args.len(),
                args.as_ptr(),
                out,
            )
        })
    }
    pub fn date_prototype(self) -> Result<Js> {
        let date = self.out(|out| unsafe { napi_create_date(self.env, 0.0, out) })?;
        self.out(|out| unsafe { napi_get_prototype(self.env, date.raw, out) })
    }
    pub fn date_millis(self) -> Result<f64> {
        let mut ms = 0.0;
        let status = unsafe { napi_get_date_value(self.env, self.raw, &mut ms) };
        if status == Status::napi_date_expected {
            return Err(crate::invalid().into());
        }
        check(status)?;
        if !ms.is_finite() {
            return Err(TemporalError::range().into());
        }
        Ok(ms)
    }
    pub fn well_known(self, symbol: WellKnown) -> Result<Js> {
        self.out(|out| unsafe { unofficial_napi_get_well_known_symbol(self.env, symbol, out) })
    }
    pub fn primitive_to_bigint(self) -> Result<Js> {
        self.out(|out| unsafe { unofficial_napi_primitive_to_bigint(self.env, self.raw, out) })
    }
    pub fn undefined(self) -> Result<Js> {
        self.out(|out| unsafe { napi_get_undefined(self.env, out) })
    }
    pub fn plain(self) -> Result<Js> {
        self.out(|out| unsafe { napi_create_object(self.env, out) })
    }
    pub fn record(self) -> Result<Js> {
        self.with_proto(self.out(|out| unsafe { napi_get_null(self.env, out) })?)
    }
    pub fn with_proto(self, prototype: Js) -> Result<Js> {
        self.out(|out| unsafe {
            node_api_create_object_with_properties(
                self.env,
                prototype.raw,
                null_mut(),
                null_mut(),
                0,
                out,
            )
        })
    }
    pub fn utf8(self, s: &str) -> Result<Js> {
        self.out(|out| unsafe {
            napi_create_string_utf8(self.env, s.as_ptr().cast(), s.len(), out)
        })
    }
    pub fn num(self, n: f64) -> Result<Js> {
        self.out(|out| unsafe { napi_create_double(self.env, n, out) })
    }
    pub fn to_number(self) -> Result<f64> {
        self.out(|out| unsafe { napi_coerce_to_number(self.env, self.raw, out) })?
            .number()
    }
    pub fn to_string_value(self) -> Result<Js> {
        self.out(|out| unsafe { napi_coerce_to_string(self.env, self.raw, out) })
    }
    pub fn define(self, key: Js, value: Js, attributes: i32) -> Result<()> {
        let desc = napi_property_descriptor {
            utf8name: null(),
            name: key.raw,
            method: None,
            getter: None,
            setter: None,
            value: value.raw,
            attributes,
            data: null_mut(),
        };
        check(unsafe { napi_define_properties(self.env, self.raw, 1, &desc) })
    }
    pub fn property(self, key: &str, value: Js) -> Result<()> {
        self.define(self.utf8(key)?, value, DATA)
    }
    pub fn descriptor(self, key: Js) -> Result<Descriptor> {
        let mut out = Descriptor::default();
        check(unsafe {
            unofficial_napi_get_own_descriptor(self.env, self.raw, key.raw, &mut out)
        })?;
        Ok(out)
    }
    pub fn accessor(self, key: Js, getter: Js, setter: Js, attributes: i32) -> Result<()> {
        check(unsafe {
            unofficial_napi_define_accessor(
                self.env, self.raw, key.raw, getter.raw, setter.raw, attributes,
            )
        })
    }
    pub fn restore(self, key: Js, desc: Descriptor) -> Result<()> {
        let js = |raw| Js { env: self.env, raw };
        if !desc.value.is_null() {
            self.define(key, js(desc.value), desc.attributes)
        } else if !desc.getter.is_null() {
            self.accessor(key, js(desc.getter), js(desc.setter), desc.attributes)
        } else {
            check(unsafe { napi_delete_property(self.env, self.raw, key.raw, null_mut()) })
        }
    }
    pub fn is_lazy(self, key: &str) -> Result<bool> {
        let mut result = false;
        let name = self.utf8(key)?;
        check(unsafe {
            unofficial_napi_is_lazy_data_property(self.env, self.raw, name.raw, &mut result)
        })?;
        Ok(result)
    }
    pub fn lazy(self, key: &str, initializer: Js) -> Result<()> {
        let names = self.out(|out| unsafe { napi_create_array_with_length(self.env, 1, out) })?;
        names.define(self.utf8("0")?, self.utf8(key)?, DATA)?;
        let status = unsafe {
            unofficial_napi_define_lazy_data_properties(
                self.env,
                self.raw,
                names.raw,
                initializer.raw,
                DATA,
            )
        };
        if status == Status::napi_generic_failure {
            return Err(TemporalError::r#type()
                .with_message("Cannot install Temporal property")
                .into());
        }
        check(status)
    }

    pub fn function(self, binding: &'static bindings::Binding) -> Result<Js> {
        let name = CString::new(binding.function_name()).map_err(|_| crate::invalid())?;
        self.out(|out| unsafe {
            unofficial_napi_create_function_with_capture(
                self.env,
                name.as_ptr(),
                binding.arity,
                binding.is_constructor(),
                Some(invoke),
                std::ptr::from_ref(binding).cast_mut().cast(),
                self.raw,
                out,
            )
        })
    }

    pub fn primitive(self, out: Output) -> Result<Js> {
        self.out(|raw| unsafe {
            match out {
                Output::Undefined => napi_get_undefined(self.env, raw),
                Output::Null => napi_get_null(self.env, raw),
                Output::Boolean(b) => napi_get_boolean(self.env, b, raw),
                Output::Number(n) => napi_create_double(self.env, n, raw),
                Output::String(s) => {
                    napi_create_string_utf8(self.env, s.as_ptr().cast(), s.len(), raw)
                }
                Output::Nanos(n) => {
                    let abs = n.unsigned_abs();
                    let words = [abs as u64, (abs >> 64) as u64];
                    napi_create_bigint_words(
                        self.env,
                        (n < 0).into(),
                        words.len(),
                        words.as_ptr(),
                        raw,
                    )
                }
                Output::Object(_) => Status::napi_invalid_arg,
            }
        })
    }
}
pub const DATA: i32 = PropertyAttributes::writable | PropertyAttributes::configurable;

#[repr(C)]
struct Capture {
    data: *mut c_void,
    value: napi_value,
}

#[repr(C)]
pub enum WellKnown {
    ToPrimitive,
    ToStringTag,
}

#[repr(C)]
#[derive(Default)]
pub struct Descriptor {
    value: napi_value,
    getter: napi_value,
    setter: napi_value,
    attributes: i32,
}

#[repr(C)]
struct TypeTag {
    lower: u64,
    upper: u64,
}

unsafe extern "C" {
    // napi-sys 2.4 does not declare the Node-API v8 type tag functions.
    fn napi_type_tag_object(env: napi_env, object: napi_value, tag: *const TypeTag) -> napi_status;
    fn napi_check_object_type_tag(
        env: napi_env,
        object: napi_value,
        tag: *const TypeTag,
        result: *mut bool,
    ) -> napi_status;
    fn unofficial_napi_get_well_known_symbol(
        env: napi_env,
        symbol: WellKnown,
        out: *mut napi_value,
    ) -> napi_status;
    fn unofficial_napi_primitive_to_bigint(
        env: napi_env,
        value: napi_value,
        out: *mut napi_value,
    ) -> napi_status;
    fn unofficial_napi_get_own_descriptor(
        env: napi_env,
        object: napi_value,
        key: napi_value,
        out: *mut Descriptor,
    ) -> napi_status;
    fn unofficial_napi_define_accessor(
        env: napi_env,
        object: napi_value,
        key: napi_value,
        getter: napi_value,
        setter: napi_value,
        attributes: i32,
    ) -> napi_status;
    fn node_api_create_object_with_properties(
        env: napi_env,
        proto: napi_value,
        names: *mut napi_value,
        values: *mut napi_value,
        count: usize,
        out: *mut napi_value,
    ) -> napi_status;
    fn unofficial_napi_get_realm_global(env: napi_env, out: *mut napi_value) -> napi_status;
    fn unofficial_napi_create_function_with_capture(
        env: napi_env,
        name: *const std::ffi::c_char,
        arity: i32,
        constructor: bool,
        cb: napi_callback,
        data: *mut c_void,
        capture: napi_value,
        out: *mut napi_value,
    ) -> napi_status;
    fn unofficial_napi_is_lazy_data_property(
        env: napi_env,
        target: napi_value,
        key: napi_value,
        result: *mut bool,
    ) -> napi_status;
    fn unofficial_napi_define_lazy_data_properties(
        env: napi_env,
        target: napi_value,
        names: napi_value,
        initializer: napi_value,
        attributes: i32,
    ) -> napi_status;
}

// Each factory has its own brand. Store only the unique serial number
// (an exact JS integer) on the private callback state. There is no registry
// of instances and no permanent handle to a realm.
static NEXT_BRAND: AtomicU64 = AtomicU64::new(1);

unsafe extern "C" fn finalize(_: napi_env, ptr: *mut c_void, _: *mut c_void) {
    // The provider clears the wrap before invoking its finalizer exactly once.
    unsafe { drop(Box::from_raw(ptr.cast::<Value>())) };
}

impl Js {
    pub fn init_brand(self) -> Result<()> {
        let serial = NEXT_BRAND
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
                (id < 1 << 53).then_some(id + 1)
            })
            .map_err(|_| crate::invalid())?;
        self.set("brand", self.num(serial as f64)?)
    }
    fn brand(self) -> Result<TypeTag> {
        Ok(TypeTag {
            lower: self.get("brand")?.number()? as u64,
            upper: 0xef31_745a_db2c_d871,
        })
    }
    pub fn store(self, object: Js, value: Value) -> Result<()> {
        let brand = self.brand()?;
        check(unsafe { napi_type_tag_object(self.env, object.raw, &brand) })?;
        let ptr = Box::into_raw(Box::new(value));
        let status = unsafe {
            napi_wrap(
                self.env,
                object.raw,
                ptr.cast(),
                Some(finalize),
                null_mut(),
                null_mut(),
            )
        };
        if status != Status::napi_ok {
            // No finalizer was registered. The box still belongs to us.
            unsafe { drop(Box::from_raw(ptr)) };
        }
        check(status)
    }
    pub fn slot(self, object: Js) -> Result<Option<Value>> {
        if !object.object()? {
            return Ok(None);
        }
        let mut matches = false;
        let brand = self.brand()?;
        check(unsafe { napi_check_object_type_tag(self.env, object.raw, &brand, &mut matches) })?;
        if !matches {
            return Ok(None);
        }
        let mut ptr = null_mut();
        let status = unsafe { napi_unwrap(self.env, object.raw, &mut ptr) };
        if status == Status::napi_invalid_arg || (status == Status::napi_ok && ptr.is_null()) {
            return Err(TemporalError::r#type()
                .with_message("Temporal value has been released")
                .into());
        }
        check(status)?;
        // Only store() wraps instances bearing this namespace's native tag.
        // Clone before any JavaScript can run or release the original.
        Ok(Some(unsafe { (&*ptr.cast::<Value>()).clone() }))
    }
}

fn finish(
    env: napi_env,
    result: std::thread::Result<Result<Js>>,
) -> std::result::Result<Js, napi_status> {
    let mut pending = false;
    let error = match result {
        Ok(Ok(v)) => return Ok(v),
        Ok(Err(Error::Napi(status))) => {
            if status == Status::napi_pending_exception {
                return Err(status);
            }
            TemporalError::general("Temporal N-API call failed")
        }
        Ok(Err(Error::Temporal(e))) => e,
        Err(_) => TemporalError::general("Temporal operation failed"),
    };
    if unsafe { napi_is_exception_pending(env, &mut pending) } == Status::napi_ok && pending {
        return Err(Status::napi_pending_exception);
    }
    let throw = match error.kind() {
        ErrorKind::Type => napi_throw_type_error,
        ErrorKind::Range | ErrorKind::Syntax => napi_throw_range_error,
        _ => napi_throw_error,
    };
    let message = CString::new(error.into_message()).unwrap_or_default();
    unsafe { throw(env, null(), message.as_ptr()) };
    Err(Status::napi_pending_exception)
}

unsafe extern "C" fn invoke(env: napi_env, info: napi_callback_info) -> napi_value {
    let result = std::panic::catch_unwind(|| -> Result<Js> {
        let mut args = [null_mut(); 10];
        let mut count = args.len();
        let mut receiver = null_mut();
        let mut data = null_mut();
        check(unsafe {
            napi_get_cb_info(
                env,
                info,
                &mut count,
                args.as_mut_ptr(),
                &mut receiver,
                &mut data,
            )
        })?;
        if args.iter().any(|v| v.is_null()) || receiver.is_null() || data.is_null() {
            return Err(crate::invalid().into());
        }
        // Only function() registers this trampoline. The provider roots the
        // capture during the call and the binding table lives for the process.
        let capture = unsafe { &*data.cast::<Capture>() };
        let binding = unsafe { &*capture.data.cast::<bindings::Binding>() };
        if binding.is_constructor() {
            let mut target = null_mut();
            check(unsafe { napi_get_new_target(env, info, &mut target) })?;
            if target.is_null() {
                return Err(TemporalError::r#type()
                    .with_message("Temporal constructor requires new")
                    .into());
            }
        }
        binding.invoke(
            Js {
                env,
                raw: capture.value,
            },
            Js { env, raw: receiver },
            args.map(|raw| Js { env, raw }),
        )
    });
    finish(env, result).map_or(null_mut(), |v| v.raw)
}

fn create(env: napi_env, install: bool, result: *mut napi_value) -> napi_status {
    if env.is_null() || result.is_null() {
        return Status::napi_invalid_arg;
    }
    let run = std::panic::catch_unwind(|| {
        let mut raw = null_mut();
        check(unsafe { unofficial_napi_get_realm_global(env, &mut raw) })?;
        bindings::create(Js { env, raw }, install)
    });
    match finish(env, run) {
        Ok(value) => {
            unsafe { *result = value.raw };
            Status::napi_ok
        }
        Err(status) => status,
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
