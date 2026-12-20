//! Thin libmpv bindings, loaded at runtime (`dlopen("libmpv.so.2")`), so the
//! binary still starts without libmpv: inline playback is then unavailable and
//! media falls back to posters + "Open in mpv".
//!
//! Only what the inline player needs: the client API (options, async
//! commands, property observation, events) and the software render API
//! (`MPV_RENDER_API_TYPE_SW`, frames into our own buffer).
// SPDX-License-Identifier: MIT

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::OnceLock;

pub type mpv_handle = c_void;
pub type mpv_render_context = c_void;

pub const FORMAT_FLAG: c_int = 3;
pub const FORMAT_INT64: c_int = 4;
pub const FORMAT_DOUBLE: c_int = 5;

pub const EVENT_NONE: c_int = 0;
pub const EVENT_SHUTDOWN: c_int = 1;
pub const EVENT_COMMAND_REPLY: c_int = 5;
pub const EVENT_END_FILE: c_int = 7;
pub const EVENT_FILE_LOADED: c_int = 8;
pub const EVENT_PROPERTY_CHANGE: c_int = 22;

pub const END_FILE_REASON_ERROR: c_int = 4;

pub const RENDER_PARAM_INVALID: c_int = 0;
pub const RENDER_PARAM_API_TYPE: c_int = 1;
pub const RENDER_PARAM_SW_SIZE: c_int = 17;
pub const RENDER_PARAM_SW_FORMAT: c_int = 18;
pub const RENDER_PARAM_SW_STRIDE: c_int = 19;
pub const RENDER_PARAM_SW_POINTER: c_int = 20;
pub const RENDER_UPDATE_FRAME: u64 = 1;

#[repr(C)]
pub struct mpv_event {
    pub event_id: c_int,
    pub error: c_int,
    pub reply_userdata: u64,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct mpv_event_property {
    pub name: *const c_char,
    pub format: c_int,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct mpv_event_end_file {
    pub reason: c_int,
    pub error: c_int,
    pub playlist_entry_id: i64,
    pub playlist_insert_id: i64,
    pub playlist_insert_num_entries: c_int,
}

#[repr(C)]
pub struct mpv_render_param {
    pub kind: c_int,
    pub data: *mut c_void,
}

pub type Callback = unsafe extern "C" fn(*mut c_void);

/// The resolved libmpv entry points.
pub struct Lib {
    pub client_api_version: unsafe extern "C" fn() -> std::ffi::c_ulong,
    pub create: unsafe extern "C" fn() -> *mut mpv_handle,
    pub initialize: unsafe extern "C" fn(*mut mpv_handle) -> c_int,
    pub terminate_destroy: unsafe extern "C" fn(*mut mpv_handle),
    pub set_option_string: unsafe extern "C" fn(*mut mpv_handle, *const c_char, *const c_char) -> c_int,
    pub command_async: unsafe extern "C" fn(*mut mpv_handle, u64, *mut *const c_char) -> c_int,
    pub observe_property: unsafe extern "C" fn(*mut mpv_handle, u64, *const c_char, c_int) -> c_int,
    pub wait_event: unsafe extern "C" fn(*mut mpv_handle, f64) -> *mut mpv_event,
    pub set_wakeup_callback: unsafe extern "C" fn(*mut mpv_handle, Option<Callback>, *mut c_void),
    pub error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    pub render_context_create: unsafe extern "C" fn(*mut *mut mpv_render_context, *mut mpv_handle, *mut mpv_render_param) -> c_int,
    pub render_context_set_update_callback: unsafe extern "C" fn(*mut mpv_render_context, Option<Callback>, *mut c_void),
    pub render_context_update: unsafe extern "C" fn(*mut mpv_render_context) -> u64,
    pub render_context_render: unsafe extern "C" fn(*mut mpv_render_context, *mut mpv_render_param) -> c_int,
    pub render_context_free: unsafe extern "C" fn(*mut mpv_render_context),
}

// The function pointers are plain code addresses into a library we never
// unload.
unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

static LIB: OnceLock<Option<Lib>> = OnceLock::new();

/// libmpv, if it can be loaded (API 2.x).
pub fn lib() -> Option<&'static Lib> {
    LIB.get_or_init(|| {
        let l = unsafe { load() };
        match &l {
            Some(l) => {
                let v = unsafe { (l.client_api_version)() };
                if v >> 16 != 2 {
                    log::warn!("libmpv client API {}.{} unsupported; inline media disabled", v >> 16, v & 0xffff);
                    return None;
                }
            }
            None => log::info!("libmpv not found; inline media disabled (posters + Open in mpv)"),
        }
        l
    })
    .as_ref()
}

unsafe fn load() -> Option<Lib> {
    let mut handle = std::ptr::null_mut();
    for name in [c"libmpv.so.2", c"libmpv.so"] {
        handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !handle.is_null() {
            break;
        }
    }
    if handle.is_null() {
        return None;
    }
    macro_rules! sym {
        ($name:literal) => {{
            let p = unsafe { libc::dlsym(handle, concat!($name, "\0").as_ptr() as *const c_char) };
            if p.is_null() {
                log::warn!("libmpv: missing symbol {}", $name);
                return None;
            }
            unsafe { std::mem::transmute::<*mut c_void, _>(p) }
        }};
    }
    Some(Lib {
        client_api_version: sym!("mpv_client_api_version"),
        create: sym!("mpv_create"),
        initialize: sym!("mpv_initialize"),
        terminate_destroy: sym!("mpv_terminate_destroy"),
        set_option_string: sym!("mpv_set_option_string"),
        command_async: sym!("mpv_command_async"),
        observe_property: sym!("mpv_observe_property"),
        wait_event: sym!("mpv_wait_event"),
        set_wakeup_callback: sym!("mpv_set_wakeup_callback"),
        error_string: sym!("mpv_error_string"),
        render_context_create: sym!("mpv_render_context_create"),
        render_context_set_update_callback: sym!("mpv_render_context_set_update_callback"),
        render_context_update: sym!("mpv_render_context_update"),
        render_context_render: sym!("mpv_render_context_render"),
        render_context_free: sym!("mpv_render_context_free"),
    })
}

impl Lib {
    pub fn err(&self, code: c_int) -> String {
        let p = unsafe { (self.error_string)(code) };
        if p.is_null() {
            return format!("mpv error {code}");
        }
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }

    /// `mpv_set_option_string`, before `mpv_initialize`.
    pub fn opt(&self, h: *mut mpv_handle, k: &str, v: &str) -> Result<(), String> {
        let (k, v) = (cstr(k), cstr(v));
        let r = unsafe { (self.set_option_string)(h, k.as_ptr(), v.as_ptr()) };
        if r < 0 { Err(format!("option {}: {}", k.to_string_lossy(), self.err(r))) } else { Ok(()) }
    }

    /// Fire-and-forget command (never blocks the caller).
    pub fn command(&self, h: *mut mpv_handle, args: &[&str]) {
        let owned: Vec<CString> = args.iter().map(|a| cstr(a)).collect();
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let r = unsafe { (self.command_async)(h, 0, ptrs.as_mut_ptr()) };
        if r < 0 {
            log::debug!("mpv command {}: {}", args.first().unwrap_or(&""), self.err(r));
        }
    }
}

/// Interior NULs can't be passed to C: strip them (our inputs never contain any).
pub fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

/// mpv refuses to start under a non-C LC_NUMERIC.
pub fn fix_numeric_locale() {
    unsafe {
        libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr());
    }
}
