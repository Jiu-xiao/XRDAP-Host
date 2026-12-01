//! C ABI wrapper for [`xrdap`].
//!
//! Designed for `koffi` / native FFI hosts (such as EmberProbe). All fallible
//! functions write errors into a caller-supplied `(err_buf, err_cap)` instead
//! of thread-local storage so they remain safe when invoked from worker pools.

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::fmt::Write as _;
use std::os::raw::c_char;
use std::panic::{self, AssertUnwindSafe};
use std::time::Duration;

use xrdap::addr::{Addr, Spec};
use xrdap::dap::Probe;
use xrdap::discover::{self, Found, ProbeEntry};
use xrdap::open::{self, OpenOptions};
use xrdap::raw::vendor::Item;
use xrdap::watch::{HostFrame, SamplerState, Var};
use xrdap::Error;

pub const XRDAP_FFI_ABI_VERSION: u32 = 2;

pub const XRDAP_OK: i32 = 0;
pub const XRDAP_ERR_INVALID_ARG: i32 = -1;
pub const XRDAP_ERR_IO: i32 = -2;
pub const XRDAP_ERR_TIMEOUT: i32 = -3;
pub const XRDAP_ERR_PROTOCOL: i32 = -4;
pub const XRDAP_ERR_STATUS: i32 = -5;
pub const XRDAP_ERR_ITEM: i32 = -6;
pub const XRDAP_ERR_TARGET: i32 = -7;
pub const XRDAP_ERR_BUSY: i32 = -8;
pub const XRDAP_ERR_SELECT: i32 = -9;
pub const XRDAP_ERR_BUFFER_TOO_SMALL: i32 = -10;
pub const XRDAP_ERR_PANIC: i32 = -99;

const FRAME_HEADER_BYTES: u32 = 32;
const FRAME_SLOT_BYTES: u32 = 8;

/// Opaque handle owning a [`Probe`] and an optional borrow-free [`SamplerState`].
pub struct XrProbe {
    probe: Probe,
    sampler: Option<SamplerState>,
    pending: VecDeque<HostFrame>,
    last_remaining: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct XrVendorInfo {
    pub version: u8,
    pub max_depth: u8,
    pub max_items: u16,
    pub features: u32,
    pub ring_bytes: u32,
    pub packet_size: u32,
    pub probe_time_us: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct XrReadItem {
    pub ap: u8,
    pub size: u8,
    pub id: u16,
    pub addr: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct XrWriteItem {
    pub ap: u8,
    pub size: u8,
    pub id: u16,
    pub addr: u32,
    pub value: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct XrSubItem {
    pub ap: u8,
    pub size: u8,
    pub id: u16,
    pub addr: u32,
    pub div: u16,
    pub phase: u16,
    pub has_phase: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct XrPollMeta {
    pub abi_version: u32,
    pub item_count: u32,
    pub frame_stride: u32,
    pub written_frames: u32,
    pub pending_frames: u32,
    pub remaining_bytes: u32,
    pub dropped: u32,
    pub skipped: u32,
    pub missing: u64,
    pub failed_values: u64,
    pub ring_bytes: u32,
    pub suggested_wait_ms: u32,
    pub clock_offset_us: i64,
    pub clock_err_us: i64,
    pub sampling_on_probe: u8,
    pub clock_valid: u8,
    pub reserved: [u8; 6],
}

fn clear_err(err_buf: *mut c_char, err_cap: usize) {
    if !err_buf.is_null() && err_cap > 0 {
        unsafe { *err_buf = 0 };
    }
}

fn write_err(err_buf: *mut c_char, err_cap: usize, msg: &str) {
    if err_buf.is_null() || err_cap == 0 {
        return;
    }
    let max = err_cap - 1;
    let bytes = msg.as_bytes();
    let mut len = bytes.len().min(max);
    while len > 0 && !msg.is_char_boundary(len) {
        len -= 1;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), err_buf as *mut u8, len);
        *err_buf.add(len) = 0;
    }
}

fn map_error(err: &Error) -> i32 {
    match err {
        Error::Usage(_) => XRDAP_ERR_INVALID_ARG,
        Error::Io(_) => XRDAP_ERR_IO,
        Error::Timeout(_) => XRDAP_ERR_TIMEOUT,
        Error::Protocol(_) => XRDAP_ERR_PROTOCOL,
        Error::Status { .. } => XRDAP_ERR_STATUS,
        Error::Item { .. } => XRDAP_ERR_ITEM,
        Error::Target(_) => XRDAP_ERR_TARGET,
        Error::Busy(_) => XRDAP_ERR_BUSY,
        Error::Select(_) => XRDAP_ERR_SELECT,
    }
}

struct FfiError {
    code: i32,
    message: String,
}

impl FfiError {
    fn invalid(msg: impl Into<String>) -> Self {
        Self {
            code: XRDAP_ERR_INVALID_ARG,
            message: msg.into(),
        }
    }

    fn buffer_too_small(msg: impl Into<String>) -> Self {
        Self {
            code: XRDAP_ERR_BUFFER_TOO_SMALL,
            message: msg.into(),
        }
    }
}

impl From<Error> for FfiError {
    fn from(err: Error) -> Self {
        Self {
            code: map_error(&err),
            message: err.to_string(),
        }
    }
}

fn guard<F>(err_buf: *mut c_char, err_cap: usize, f: F) -> i32
where
    F: FnOnce() -> std::result::Result<(), FfiError>,
{
    clear_err(err_buf, err_cap);
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => XRDAP_OK,
        Ok(Err(e)) => {
            write_err(err_buf, err_cap, &e.message);
            e.code
        }
        Err(_) => {
            write_err(err_buf, err_cap, "xrdap-ffi panicked across FFI boundary");
            XRDAP_ERR_PANIC
        }
    }
}

unsafe fn probe_mut<'a>(probe: *mut XrProbe) -> std::result::Result<&'a mut XrProbe, FfiError> {
    if probe.is_null() {
        return Err(FfiError::invalid("probe handle is null"));
    }
    Ok(&mut *probe)
}

fn validate_static_item(size: u8, addr: u32) -> std::result::Result<(), FfiError> {
    if !matches!(size, 1 | 2 | 4 | 8) {
        return Err(FfiError::invalid(format!(
            "unsupported item size {size}: supported sizes are 1, 2, 4, or 8 bytes"
        )));
    }
    let align = if size == 8 { 4 } else { size as u32 };
    if !addr.is_multiple_of(align) {
        return Err(FfiError::invalid(format!(
            "address 0x{addr:08X} is not aligned to {align} bytes"
        )));
    }
    Ok(())
}

fn json_push_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_push_opt_str(out: &mut String, s: Option<&str>) {
    match s {
        Some(v) => json_push_str(out, v),
        None => out.push_str("null"),
    }
}

fn json_push_link(out: &mut String, f: &Found) {
    out.push('{');
    out.push_str("\"kind\":");
    match &f.addr {
        Addr::Usb { .. } => json_push_str(out, "usb"),
        Addr::Serial { .. } => json_push_str(out, "serial"),
        Addr::Tcp { .. } => json_push_str(out, "tcp"),
    }
    out.push_str(",\"spec\":");
    json_push_str(out, &f.addr.spec());
    match &f.addr {
        Addr::Usb { serial } => {
            out.push_str(",\"usbSerial\":");
            json_push_opt_str(out, serial.as_deref());
        }
        Addr::Serial { port } => {
            out.push_str(",\"port\":");
            json_push_str(out, port);
        }
        Addr::Tcp { host } => {
            out.push_str(",\"host\":");
            json_push_str(out, host);
        }
    }
    out.push_str(",\"note\":");
    json_push_opt_str(out, f.note.as_deref());
    out.push('}');
}

fn entries_to_json(entries: &[ProbeEntry]) -> String {
    let mut out = String::from("[");
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('{');
        out.push_str("\"serial\":");
        json_push_opt_str(&mut out, entry.serial.as_deref());
        out.push_str(",\"product\":");
        json_push_opt_str(&mut out, entry.product.as_deref());
        out.push_str(",\"bestSpec\":");
        json_push_str(&mut out, &entry.best().spec());
        out.push_str(",\"links\":[");
        for (j, link) in entry.links.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            json_push_link(&mut out, link);
        }
        out.push_str("]}");
    }
    out.push(']');
    out
}

fn populate_meta(
    meta: &mut XrPollMeta,
    sampler: &SamplerState,
    pending_frames: usize,
    written_frames: u32,
    remaining_bytes: u32,
) {
    let item_count = sampler.items().len() as u32;
    let frame_stride = FRAME_HEADER_BYTES + FRAME_SLOT_BYTES * item_count;
    let stats = sampler.stats();
    let (clock_valid, clock_offset_us, clock_err_us) = match sampler.clock_offset() {
        Some((off, err)) => (1, off, err),
        None => (0, 0, 0),
    };
    *meta = XrPollMeta {
        abi_version: XRDAP_FFI_ABI_VERSION,
        item_count,
        frame_stride,
        written_frames,
        pending_frames: pending_frames.min(u32::MAX as usize) as u32,
        remaining_bytes,
        dropped: stats.dropped,
        skipped: stats.skipped,
        missing: stats.missing,
        failed_values: stats.failed_values,
        ring_bytes: stats.ring_bytes,
        suggested_wait_ms: sampler.poll_interval().as_millis().min(u32::MAX as u128) as u32,
        clock_offset_us,
        clock_err_us,
        sampling_on_probe: u8::from(sampler.sampling_on_probe()),
        clock_valid,
        reserved: [0; 6],
    };
}

fn encode_frame(frame: &HostFrame, item_count: usize, dst: &mut [u8]) {
    dst[0..8].copy_from_slice(&frame.tick.to_le_bytes());
    dst[8..16].copy_from_slice(&frame.probe_us.to_le_bytes());
    dst[16..24].copy_from_slice(&frame.host_unix_us.to_le_bytes());
    let mut present_bitmap: u32 = 0;
    let mut fail_bitmap: u32 = 0;
    for i in 0..item_count {
        let mut le = [0u8; 8];
        match frame.values.get(i) {
            Some(Some(Some(bytes))) => {
                present_bitmap |= 1u32 << i;
                let copy_len = bytes.len().min(8);
                le[..copy_len].copy_from_slice(&bytes[..copy_len]);
            }
            Some(Some(None)) => {
                present_bitmap |= 1u32 << i;
                fail_bitmap |= 1u32 << i;
            }
            _ => {}
        }
        let at = FRAME_HEADER_BYTES as usize + i * FRAME_SLOT_BYTES as usize;
        dst[at..at + 8].copy_from_slice(&le);
    }
    dst[24..28].copy_from_slice(&present_bitmap.to_le_bytes());
    dst[28..32].copy_from_slice(&fail_bitmap.to_le_bytes());
}

/// Discover XR-DAP probes on USB, mDNS, and optionally serial ports.
///
/// Caller must free `*out_json` with [`xrdap_free_string`].
///
/// # Safety
///
/// - `out_json` must be non-null, properly aligned, and valid for writes of `*mut c_char`.
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_discover_json(
    ask_serial: u8,
    timeout_ms: u32,
    out_json: *mut *mut c_char,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        if out_json.is_null() {
            return Err(FfiError::invalid("out_json is null"));
        }
        *out_json = std::ptr::null_mut();
        let mut opts = discover::Options {
            ask_serial: ask_serial != 0,
            ..Default::default()
        };
        if timeout_ms > 0 {
            opts.time = Duration::from_millis(timeout_ms as u64);
        }
        let entries = discover::group(discover::find(&opts));
        let json = entries_to_json(&entries);
        let cstr = CString::new(json)
            .map_err(|e| FfiError::invalid(format!("JSON contains NUL byte: {e}")))?;
        *out_json = cstr.into_raw();
        Ok(())
    })
}

/// Free a string previously returned by [`xrdap_discover_json`].
///
/// # Safety
///
/// - `ptr` must be null or a pointer previously returned via `out_json` from [`xrdap_discover_json`]
///   that has not already been freed.
#[no_mangle]
pub unsafe extern "C" fn xrdap_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        drop(CString::from_raw(ptr));
    }));
}

/// Open a probe by spec (`NULL` / `""` / `"auto"` selects the unique probe).
///
/// # Safety
///
/// - `spec` must be null or point to a valid NUL-terminated C string for the duration of this call.
/// - `out_probe` must be non-null, properly aligned, and valid for writes of `*mut XrProbe`.
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_open(
    spec: *const c_char,
    timeout_ms: u32,
    out_probe: *mut *mut XrProbe,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        if out_probe.is_null() {
            return Err(FfiError::invalid("out_probe is null"));
        }
        *out_probe = std::ptr::null_mut();
        let parsed = if spec.is_null() {
            Spec::Auto
        } else {
            let s = CStr::from_ptr(spec)
                .to_str()
                .map_err(|e| FfiError::invalid(format!("spec is not valid UTF-8: {e}")))?;
            if s.trim().eq_ignore_ascii_case("auto") {
                Spec::Auto
            } else {
                Spec::parse(s)
            }
        };
        let opts = if timeout_ms > 0 {
            let t = Duration::from_millis(timeout_ms as u64);
            OpenOptions {
                timeout: t,
                baud: None,
                serial_wait: t,
                discover_time: t.min(Duration::from_millis(1500)),
            }
        } else {
            OpenOptions::default()
        };
        let probe = open::open(&parsed, &opts)?;
        let boxed = Box::new(XrProbe {
            probe,
            sampler: None,
            pending: VecDeque::new(),
            last_remaining: 0,
        });
        *out_probe = Box::into_raw(boxed);
        Ok(())
    })
}

/// Stop sampling if running, send `DAP_Disconnect`, and free the probe handle.
///
/// # Safety
///
/// - `probe` must be null or a valid pointer previously returned by [`xrdap_open`] that has not
///   already been closed and is not concurrently accessed by any other call.
#[no_mangle]
pub unsafe extern "C" fn xrdap_close(probe: *mut XrProbe) {
    if probe.is_null() {
        return;
    }
    let _ = panic::catch_unwind(AssertUnwindSafe(|| {
        let mut inner = Box::from_raw(probe);
        if let Some(ref mut sampler) = inner.sampler {
            if sampler.is_running() {
                let _ = sampler.stop_sampling(&mut inner.probe);
            }
        }
        inner.probe.disconnect();
    }));
}

/// Query `0x80 INFO` (requires protocol v2) and perform full SWD + ADIv5 power-up.
///
/// # Safety
///
/// - `probe` must be a valid handle from [`xrdap_open`], exclusively accessed for this call.
/// - `out_dpidr` must be non-null, properly aligned, and valid for writes of `u32`.
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_connect_swd(
    probe: *mut XrProbe,
    clock_hz: u32,
    out_dpidr: *mut u32,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        let inner = probe_mut(probe)?;
        if out_dpidr.is_null() {
            return Err(FfiError::invalid("out_dpidr is null"));
        }
        if clock_hz == 0 {
            return Err(FfiError::invalid("clock_hz must be > 0"));
        }
        let target = inner.probe.connect(clock_hz)?;
        *out_dpidr = target.dpidr;
        Ok(())
    })
}

/// Query probe packet size and `0x80 INFO` capabilities.
///
/// # Safety
///
/// - `probe` must be a valid handle from [`xrdap_open`], exclusively accessed for this call.
/// - `out_info` must be non-null, properly aligned, and valid for writes of [`XrVendorInfo`].
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_info(
    probe: *mut XrProbe,
    out_info: *mut XrVendorInfo,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        let inner = probe_mut(probe)?;
        if out_info.is_null() {
            return Err(FfiError::invalid("out_info is null"));
        }
        let packet_size = inner.probe.query_packet_size()?;
        let info = inner.probe.vendor_info()?;
        *out_info = XrVendorInfo {
            version: info.version,
            max_depth: info.max_depth,
            max_items: info.max_items,
            features: info.features,
            ring_bytes: info.ring_bytes,
            packet_size: packet_size.min(u32::MAX as usize) as u32,
            probe_time_us: info.probe_time_us,
        };
        Ok(())
    })
}

/// Read `1..N` static aligned 1/2/4/8-byte items via `0x81 READ` (8-byte items require 4-byte alignment).
///
/// # Safety
///
/// - `probe` must be a valid handle from [`xrdap_open`], exclusively accessed for this call.
/// - `items` must be non-null, properly aligned, and valid for reads of `count` [`XrReadItem`] elements.
/// - `out_values` must be non-null, properly aligned, and valid for writes of `count` `u64` elements.
/// - `out_statuses` must be non-null and valid for writes of `count` `u8` elements.
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_read_static(
    probe: *mut XrProbe,
    items: *const XrReadItem,
    count: u32,
    out_values: *mut u64,
    out_statuses: *mut u8,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        let inner = probe_mut(probe)?;
        if count == 0 {
            return Err(FfiError::invalid("count must be > 0"));
        }
        if items.is_null() || out_values.is_null() || out_statuses.is_null() {
            return Err(FfiError::invalid(
                "items, out_values, or out_statuses is null",
            ));
        }
        let slice = std::slice::from_raw_parts(items, count as usize);
        let mut rust_items = Vec::with_capacity(slice.len());
        for it in slice {
            validate_static_item(it.size, it.addr)?;
            rust_items.push(Item {
                ap: it.ap,
                id: it.id,
                size: it.size,
                base: it.addr,
                derefs: Vec::new(),
                final_off: 0,
            });
        }
        let results = inner.probe.read(&rust_items)?;
        if results.len() != slice.len() {
            return Err(FfiError {
                code: XRDAP_ERR_PROTOCOL,
                message: format!(
                    "expected {} read results, got {}",
                    slice.len(),
                    results.len()
                ),
            });
        }
        let vals = std::slice::from_raw_parts_mut(out_values, slice.len());
        let statuses = std::slice::from_raw_parts_mut(out_statuses, slice.len());
        for (i, res) in results.iter().enumerate() {
            statuses[i] = res.status;
            let mut le = [0u8; 8];
            if res.status == 0 {
                let copy_len = res.value.len().min(8);
                le[..copy_len].copy_from_slice(&res.value[..copy_len]);
            }
            vals[i] = u64::from_le_bytes(le);
        }
        Ok(())
    })
}

/// Write `1..N` static aligned 1/2/4/8-byte items via `0x82 WRITE` (8-byte items require 4-byte alignment).
///
/// # Safety
///
/// - `probe` must be a valid handle from [`xrdap_open`], exclusively accessed for this call.
/// - `items` must be non-null, properly aligned, and valid for reads of `count` [`XrWriteItem`] elements.
/// - `out_statuses` must be non-null and valid for writes of `count` `u8` elements.
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_write_static(
    probe: *mut XrProbe,
    items: *const XrWriteItem,
    count: u32,
    out_statuses: *mut u8,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        let inner = probe_mut(probe)?;
        if count == 0 {
            return Err(FfiError::invalid("count must be > 0"));
        }
        if items.is_null() || out_statuses.is_null() {
            return Err(FfiError::invalid("items or out_statuses is null"));
        }
        let slice = std::slice::from_raw_parts(items, count as usize);
        let mut rust_items = Vec::with_capacity(slice.len());
        for it in slice {
            validate_static_item(it.size, it.addr)?;
            let le = it.value.to_le_bytes();
            rust_items.push((
                Item {
                    ap: it.ap,
                    id: it.id,
                    size: it.size,
                    base: it.addr,
                    derefs: Vec::new(),
                    final_off: 0,
                },
                le[..it.size as usize].to_vec(),
            ));
        }
        let results = inner.probe.write(&rust_items)?;
        if results.len() != slice.len() {
            return Err(FfiError {
                code: XRDAP_ERR_PROTOCOL,
                message: format!(
                    "expected {} write results, got {}",
                    slice.len(),
                    results.len()
                ),
            });
        }
        let statuses = std::slice::from_raw_parts_mut(out_statuses, slice.len());
        for (i, res) in results.iter().enumerate() {
            statuses[i] = res.status;
        }
        Ok(())
    })
}

/// Start probe-side hardware-timed sampling (`0x83 SUB_START`).
///
/// # Safety
///
/// - `probe` must be a valid handle from [`xrdap_open`], exclusively accessed for this call.
/// - `items` must be non-null, properly aligned, and valid for reads of `count` [`XrSubItem`] elements.
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_sub_start(
    probe: *mut XrProbe,
    period_us: u32,
    drop_new_on_full: u8,
    items: *const XrSubItem,
    count: u32,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        let inner = probe_mut(probe)?;
        if inner.sampler.as_ref().is_some_and(SamplerState::is_running) {
            return Err(FfiError {
                code: XRDAP_ERR_BUSY,
                message: "sampling is already running on this probe handle".into(),
            });
        }
        if period_us == 0 {
            return Err(FfiError::invalid("period_us must be > 0"));
        }
        if count == 0 || count > 32 {
            return Err(FfiError::invalid(format!(
                "count must be in 1..=32, got {count}"
            )));
        }
        if items.is_null() {
            return Err(FfiError::invalid("items is null"));
        }
        let slice = std::slice::from_raw_parts(items, count as usize);
        let mut vars = Vec::with_capacity(slice.len());
        for it in slice {
            validate_static_item(it.size, it.addr)?;
            if it.div == 0 {
                return Err(FfiError::invalid("item div must be >= 1"));
            }
            let phase = if it.has_phase != 0 {
                if it.phase >= it.div {
                    return Err(FfiError::invalid(format!(
                        "item phase {} must be < div {}",
                        it.phase, it.div
                    )));
                }
                Some(it.phase)
            } else {
                None
            };
            vars.push(Var {
                item: Item {
                    ap: it.ap,
                    id: it.id,
                    size: it.size,
                    base: it.addr,
                    derefs: Vec::new(),
                    final_off: 0,
                },
                div: it.div,
                phase,
            });
        }
        let state = SamplerState::start(&mut inner.probe, vars, period_us, drop_new_on_full != 0)?;
        inner.pending.clear();
        inner.last_remaining = 0;
        inner.sampler = Some(state);
        Ok(())
    })
}

/// Poll buffered/probe frames into `out_buf` (stride `32 + 8 * item_count` bytes per frame).
///
/// If `buf_cap` cannot hold even one frame, returns [`XRDAP_ERR_BUFFER_TOO_SMALL`] without
/// discarding any pending frames.
///
/// # Safety
///
/// - `probe` must be a valid handle from [`xrdap_open`], exclusively accessed for this call.
/// - `out_meta` must be non-null, properly aligned, and valid for writes of [`XrPollMeta`].
/// - `out_buf` must be non-null (when `buf_cap >= stride`) and valid for writes of `buf_cap` bytes,
///   and must not alias `out_meta` or `err_buf`.
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_sub_poll(
    probe: *mut XrProbe,
    out_buf: *mut u8,
    buf_cap: u32,
    out_meta: *mut XrPollMeta,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        let inner = probe_mut(probe)?;
        if out_meta.is_null() {
            return Err(FfiError::invalid("out_meta is null"));
        }
        let sampler = inner
            .sampler
            .as_mut()
            .ok_or_else(|| FfiError::invalid("sampling has not been started"))?;
        let item_count = sampler.items().len();
        let stride = FRAME_HEADER_BYTES
            .checked_add(FRAME_SLOT_BYTES * item_count as u32)
            .ok_or_else(|| FfiError::invalid("frame stride overflow"))?;
        if buf_cap < stride {
            populate_meta(
                &mut *out_meta,
                sampler,
                inner.pending.len(),
                0,
                inner.last_remaining,
            );
            return Err(FfiError::buffer_too_small(format!(
                "buf_cap {buf_cap} is smaller than one frame ({stride} bytes)"
            )));
        }
        if out_buf.is_null() {
            return Err(FfiError::invalid("out_buf is null"));
        }
        if inner.pending.is_empty() {
            let (frames, remaining) = sampler.poll(&mut inner.probe)?;
            inner.last_remaining = remaining;
            inner.pending.extend(frames);
        }
        let max_frames = (buf_cap / stride) as usize;
        let to_write = inner.pending.len().min(max_frames);
        let out_slice = std::slice::from_raw_parts_mut(out_buf, to_write * stride as usize);
        for idx in 0..to_write {
            let frame = inner.pending.pop_front().expect("checked len");
            let off = idx * stride as usize;
            encode_frame(
                &frame,
                item_count,
                &mut out_slice[off..off + stride as usize],
            );
        }
        populate_meta(
            &mut *out_meta,
            sampler,
            inner.pending.len(),
            to_write as u32,
            inner.last_remaining,
        );
        Ok(())
    })
}

/// Stop probe-side sampling (`0x84 00`). Does NOT drop pending frames; drain them via
/// [`xrdap_sub_poll`] until `pending_frames == 0 && remaining_bytes == 0 && sampling_on_probe == 0`.
///
/// # Safety
///
/// - `probe` must be a valid handle from [`xrdap_open`], exclusively accessed for this call.
/// - `err_buf` must be either null or valid for writes of `err_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn xrdap_sub_stop(
    probe: *mut XrProbe,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32 {
    guard(err_buf, err_cap, || {
        let inner = probe_mut(probe)?;
        if let Some(ref mut sampler) = inner.sampler {
            sampler.stop_sampling(&mut inner.probe)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_static_item_supports_1_2_4_8_bytes() {
        assert!(validate_static_item(1, 0x2000_0001).is_ok());
        assert!(validate_static_item(2, 0x2000_0002).is_ok());
        assert!(validate_static_item(4, 0x2000_0004).is_ok());
        assert!(validate_static_item(8, 0x2000_0004).is_ok());
        assert!(validate_static_item(8, 0x2000_0002).is_err());
        assert!(validate_static_item(3, 0x2000_0000).is_err());
    }

    #[test]
    fn encode_frame_packs_8_byte_slots() {
        let frame = HostFrame {
            tick: 7,
            probe_us: 1234,
            host_unix_us: 9999,
            values: vec![
                Some(Some(vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])),
                Some(None),
                None,
            ],
        };
        let stride = (FRAME_HEADER_BYTES + FRAME_SLOT_BYTES * 3) as usize;
        assert_eq!(stride, 56);
        let mut buf = vec![0xAAu8; stride];
        encode_frame(&frame, 3, &mut buf);
        assert_eq!(u32::from_le_bytes(buf[24..28].try_into().unwrap()), 0b011);
        assert_eq!(u32::from_le_bytes(buf[28..32].try_into().unwrap()), 0b010);
        assert_eq!(
            u64::from_le_bytes(buf[32..40].try_into().unwrap()),
            0x8877_6655_4433_2211
        );
        assert_eq!(u64::from_le_bytes(buf[40..48].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(buf[48..56].try_into().unwrap()), 0);
    }

    #[test]
    fn write_static_rejects_null_handle() {
        let item = XrWriteItem {
            ap: 0,
            size: 8,
            id: 1,
            addr: 0x2000_0000,
            value: 0x0102_0304_0506_0708,
        };
        let mut st = 0u8;
        let mut err = [0 as c_char; 128];
        let rc = unsafe {
            xrdap_write_static(
                std::ptr::null_mut(),
                &item,
                1,
                &mut st,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        assert_eq!(rc, XRDAP_ERR_INVALID_ARG);
    }
}
