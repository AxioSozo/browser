//! macOS transport: Mach messages carrying engine-surface-v2 bytes, IOSurfaces as port
//! descriptors (contracts/engine-surface-v2.md §7.1).
//!
//! Layout of every message: `mach_msg_header_t`, then for complex messages a
//! `mach_msg_body_t` and N port descriptors (12 bytes each), then the wire bytes. The
//! receiver authenticates the sender with the kernel audit trailer (the pid until CONNECT,
//! then the whole audit token, which includes the pid version), accepts only port
//! descriptors with a send right, requires exactly the handle count the wire message
//! needs, and destroys every right of every message it rejects.
//!
//! The bootstrap service name is only for CONNECT: CONNECTED carries a send right to a
//! fresh, unnamed port, the host sends everything else there, and the shell destroys the
//! service port. A process that looked the name up can no longer reach the channel.

#![allow(non_upper_case_globals, non_camel_case_types)]

use std::ffi::{c_void, CString};
use std::ptr;

use mach2::bootstrap::{bootstrap_check_in, bootstrap_look_up, bootstrap_port};
use mach2::kern_return::{kern_return_t, KERN_SUCCESS};
use mach2::mach_port::{mach_port_allocate, mach_port_deallocate, mach_port_insert_right, mach_port_mod_refs};
use mach2::message::*;
use mach2::port::{mach_port_t, MACH_PORT_NULL, MACH_PORT_RIGHT_RECEIVE};
use mach2::traps::mach_task_self;

use crate::state::{HandleFacts, HandleKey};
use crate::wire::{self, BufferAdd, Direction, Envelope, Platform, Storage};

pub const MSG_ID_BASE: i32 = 0x4158_0000;
pub const MAX_DESCRIPTORS: usize = 4;
const HEADER: usize = std::mem::size_of::<mach_msg_header_t>();
const BODY: usize = std::mem::size_of::<mach_msg_body_t>();
const PORT_DESCRIPTOR: usize = std::mem::size_of::<mach_msg_port_descriptor_t>();
const AUDIT_TRAILER: usize = std::mem::size_of::<mach_msg_audit_trailer_t>();
/// Big enough for any valid message plus the audit trailer, with room to spare so a
/// slightly oversized message is received (and rejected) rather than destroyed by the
/// kernel unseen.
pub const RECEIVE_BUFFER: usize = 8192;
const MACH_NOTIFY_DEAD_NAME: i32 = 0o110;
const MACH_PORT_LIMITS_INFO: i32 = 1;
pub const MACH_PORT_RIGHT_SEND_COUNT: u32 = 0;

#[allow(non_snake_case)]
const fn MACH_RCV_TRAILER_TYPE(value: u32) -> i32 {
    ((value & 0xf) << 28) as i32
}
#[allow(non_snake_case)]
const fn MACH_RCV_TRAILER_ELEMENTS(value: u32) -> i32 {
    ((value & 0xf) << 24) as i32
}
const RECEIVE_OPTIONS: i32 = MACH_RCV_MSG
    | MACH_RCV_TIMEOUT
    | MACH_RCV_TRAILER_TYPE(MACH_MSG_TRAILER_FORMAT_0)
    | MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT);

// ---------------------------------------------------------------------------------------
// FFI: IOSurface, CoreFoundation, the Mach calls mach2 lacks, clocks.

pub type IOSurfaceRef = *mut c_void;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFNumberRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFIndex = isize;
type CFTypeID = usize;

#[repr(C)]
pub struct CFDictionaryCallBacks {
    _private: [u8; 0],
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryCallBacks;
    static kCFBooleanTrue: CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: CFIndex,
        key_callbacks: *const CFDictionaryCallBacks,
        value_callbacks: *const CFDictionaryCallBacks,
    ) -> CFDictionaryRef;
    fn CFNumberCreate(allocator: CFAllocatorRef, kind: CFIndex, value: *const c_void) -> CFNumberRef;
    fn CFStringCreateWithCString(allocator: CFAllocatorRef, value: *const i8, encoding: u32) -> CFStringRef;
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFDictionaryGetTypeID() -> CFTypeID;
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    fn CFBooleanGetTypeID() -> CFTypeID;
    fn CFBooleanGetValue(value: CFTypeRef) -> u8;
    fn CFNumberGetTypeID() -> CFTypeID;
    fn CFNumberGetValue(number: CFNumberRef, kind: CFIndex, value: *mut c_void) -> u8;
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    static kIOSurfaceWidth: CFStringRef;
    static kIOSurfaceHeight: CFStringRef;
    static kIOSurfaceBytesPerElement: CFStringRef;
    static kIOSurfaceBytesPerRow: CFStringRef;
    static kIOSurfacePixelFormat: CFStringRef;
    static kIOSurfaceIsGlobal: CFStringRef;
    fn IOSurfaceCreate(properties: CFDictionaryRef) -> IOSurfaceRef;
    fn IOSurfaceCreateMachPort(surface: IOSurfaceRef) -> mach_port_t;
    fn IOSurfaceLookupFromMachPort(port: mach_port_t) -> IOSurfaceRef;
    fn IOSurfaceGetID(surface: IOSurfaceRef) -> u32;
    fn IOSurfaceGetWidth(surface: IOSurfaceRef) -> usize;
    fn IOSurfaceGetHeight(surface: IOSurfaceRef) -> usize;
    fn IOSurfaceGetBytesPerRow(surface: IOSurfaceRef) -> usize;
    fn IOSurfaceGetBytesPerElement(surface: IOSurfaceRef) -> usize;
    fn IOSurfaceGetPixelFormat(surface: IOSurfaceRef) -> u32;
    fn IOSurfaceGetAllocSize(surface: IOSurfaceRef) -> usize;
    fn IOSurfaceGetPlaneCount(surface: IOSurfaceRef) -> usize;
    fn IOSurfaceGetBaseAddress(surface: IOSurfaceRef) -> *mut c_void;
    fn IOSurfaceLock(surface: IOSurfaceRef, options: u32, seed: *mut u32) -> kern_return_t;
    fn IOSurfaceUnlock(surface: IOSurfaceRef, options: u32, seed: *mut u32) -> kern_return_t;
    fn IOSurfaceIsInUse(surface: IOSurfaceRef) -> u8;
    fn IOSurfaceCopyValue(surface: IOSurfaceRef, key: CFStringRef) -> CFTypeRef;
}

#[repr(C)]
struct mach_port_limits_t {
    mpl_qlimit: u32,
}

unsafe extern "C" {
    fn mach_port_request_notification(
        task: mach_port_t,
        name: mach_port_t,
        msgid: i32,
        sync: u32,
        notify: mach_port_t,
        notify_poly: u32,
        previous: *mut mach_port_t,
    ) -> kern_return_t;
    fn mach_port_set_attributes(
        task: mach_port_t,
        name: mach_port_t,
        flavor: i32,
        info: *const i32,
        count: u32,
    ) -> kern_return_t;
    fn mach_port_get_refs(task: mach_port_t, name: mach_port_t, right: u32, refs: *mut u32) -> kern_return_t;
    fn mach_port_names(
        task: mach_port_t,
        names: *mut *mut mach_port_t,
        names_count: *mut u32,
        types: *mut *mut u32,
        types_count: *mut u32,
    ) -> kern_return_t;
    fn vm_deallocate(task: mach_port_t, address: usize, size: usize) -> kern_return_t;
    fn clock_gettime_nsec_np(clock: u32) -> u64;
    fn mach_wait_until(deadline: u64) -> kern_return_t;
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut [u32; 2]) -> kern_return_t;
    fn pthread_set_qos_class_self_np(qos: u32, relative_priority: i32) -> i32;
}

const CLOCK_UPTIME_RAW: u32 = 8;
const CLOCK_THREAD_CPUTIME_ID: u32 = 16;
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
const kCFNumberSInt32Type: CFIndex = 3;
const kCFStringEncodingUTF8: u32 = 0x0800_0100;
const kIOSurfaceLockReadOnly: u32 = 1;
/// IOSurface pixel formats ('BGRA' and 'RGBA' as OSType).
pub const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
pub const PIXEL_FORMAT_RGBA: u32 = u32::from_be_bytes(*b"RGBA");

/// Monotonic nanoseconds shared by all processes (mach_absolute_time scaled).
pub fn now_ns() -> u64 {
    unsafe { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) }
}

/// Sleeps until the CLOCK_UPTIME_RAW instant `deadline_ns` (absolute, precise).
pub fn sleep_until_ns(deadline_ns: u64) {
    let mut timebase = [0u32; 2];
    unsafe {
        mach_timebase_info(&mut timebase);
        let now = now_ns();
        if deadline_ns <= now {
            return;
        }
        let delta_ticks = ((deadline_ns - now) as u128 * timebase[1] as u128 / timebase[0] as u128) as u64;
        mach_wait_until(mach_absolute_time() + delta_ticks);
    }
}

pub fn thread_cpu_ns() -> u64 {
    unsafe { clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) }
}

/// Display-link style real-time scheduling (Mach time-constraint policy) for the
/// calling thread, as CVDisplayLink and audio threads use.
///
/// This has a security effect: a real-time thread preempts every timeshare thread, and
/// the kernel's fail-safe demotes one that keeps overrunning `computation_ns` only after
/// it has held a core for a long stretch. A thread with this policy that does work a
/// host can trigger (receiving messages) must cap that work per period itself
/// ([`crate::cap::CpuCap`]); the security review measured an uncapped receive thread held
/// by a stranger's flood.
pub fn set_time_constraint(period_ns: u64, computation_ns: u64, constraint_ns: u64) -> bool {
    use mach2::thread_policy::{
        thread_policy_set, thread_time_constraint_policy, THREAD_TIME_CONSTRAINT_POLICY,
        THREAD_TIME_CONSTRAINT_POLICY_COUNT,
    };
    let mut timebase = [0u32; 2];
    unsafe { mach_timebase_info(&mut timebase) };
    let ticks = |ns: u64| (ns as u128 * timebase[1] as u128 / timebase[0] as u128) as u32;
    let policy = thread_time_constraint_policy {
        period: ticks(period_ns),
        computation: ticks(computation_ns),
        constraint: ticks(constraint_ns),
        preemptible: 1,
    };
    unsafe {
        let thread = mach2::mach_init::mach_thread_self();
        let kr = thread_policy_set(
            thread,
            THREAD_TIME_CONSTRAINT_POLICY,
            &policy as *const thread_time_constraint_policy as *mut i32,
            THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        );
        mach_port_deallocate(mach_task_self(), thread);
        kr == KERN_SUCCESS
    }
}

/// Compositor-thread QoS (the shell's frame thread runs at this class).
pub fn set_interactive_qos() {
    unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

/// User references this task holds on `name` for `right` (leak checks).
pub fn port_refs(name: mach_port_t, right: u32) -> u32 {
    let mut refs = 0u32;
    if unsafe { mach_port_get_refs(mach_task_self(), name, right, &mut refs) } != KERN_SUCCESS {
        return u32::MAX;
    }
    refs
}

/// Number of port names in this task (leak checks).
pub fn port_name_count() -> usize {
    unsafe {
        let mut names: *mut mach_port_t = ptr::null_mut();
        let mut types: *mut u32 = ptr::null_mut();
        let (mut count, mut types_count) = (0u32, 0u32);
        let task = mach_task_self();
        if mach_port_names(task, &mut names, &mut count, &mut types, &mut types_count) != KERN_SUCCESS {
            return usize::MAX;
        }
        vm_deallocate(task, names as usize, count as usize * 4);
        vm_deallocate(task, types as usize, types_count as usize * 4);
        count as usize
    }
}

// ---------------------------------------------------------------------------------------
// IOSurface

/// An owned (+1) IOSurface reference.
pub struct Surface(IOSurfaceRef);

unsafe impl Send for Surface {}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0 as CFTypeRef) }
    }
}

fn cf_number(value: i32) -> CFNumberRef {
    unsafe { CFNumberCreate(ptr::null(), kCFNumberSInt32Type, &value as *const i32 as *const c_void) }
}

impl Surface {
    /// A non-global BGRA surface with 64-byte aligned rows (or a global one, for the
    /// negative tests only: v2 receivers reject global surfaces).
    pub fn create(width: u32, height: u32, pixel_format: u32, global: bool) -> Option<Surface> {
        let stride = (width as i32 * 4 + 63) & !63;
        unsafe {
            let mut keys: Vec<CFTypeRef> = vec![
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ];
            let mut values: Vec<CFTypeRef> = vec![
                cf_number(width as i32),
                cf_number(height as i32),
                cf_number(4),
                cf_number(stride),
                cf_number(pixel_format as i32),
            ];
            if global {
                keys.push(kIOSurfaceIsGlobal);
                values.push(kCFBooleanTrue);
            }
            let dict = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                keys.len() as CFIndex,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            for value in &values[..5] {
                CFRelease(*value);
            }
            let surface = IOSurfaceCreate(dict);
            CFRelease(dict);
            if surface.is_null() {
                None
            } else {
                Some(Surface(surface))
            }
        }
    }

    pub fn raw(&self) -> IOSurfaceRef {
        self.0
    }
    pub fn id(&self) -> u32 {
        unsafe { IOSurfaceGetID(self.0) }
    }
    pub fn width(&self) -> usize {
        unsafe { IOSurfaceGetWidth(self.0) }
    }
    pub fn height(&self) -> usize {
        unsafe { IOSurfaceGetHeight(self.0) }
    }
    pub fn bytes_per_row(&self) -> usize {
        unsafe { IOSurfaceGetBytesPerRow(self.0) }
    }
    pub fn alloc_size(&self) -> usize {
        unsafe { IOSurfaceGetAllocSize(self.0) }
    }
    pub fn in_use(&self) -> bool {
        unsafe { IOSurfaceIsInUse(self.0) != 0 }
    }
    pub fn pixel_format(&self) -> u32 {
        unsafe { IOSurfaceGetPixelFormat(self.0) }
    }
    pub fn plane_count(&self) -> usize {
        unsafe { IOSurfaceGetPlaneCount(self.0) }
    }
    pub fn bytes_per_element(&self) -> usize {
        unsafe { IOSurfaceGetBytesPerElement(self.0) }
    }

    /// Looks up the surface behind a received send right and always deallocates the
    /// right. `None` when the port is not an IOSurface port.
    pub fn from_port(port: mach_port_t) -> Option<Surface> {
        let raw = unsafe { IOSurfaceLookupFromMachPort(port) };
        unsafe { mach_port_deallocate(mach_task_self(), port) };
        if raw.is_null() {
            None
        } else {
            Some(Surface(raw))
        }
    }

    /// A send right for this surface (the caller moves it into a message).
    pub fn make_port(&self) -> mach_port_t {
        unsafe { IOSurfaceCreateMachPort(self.0) }
    }

    /// CPU write (producer "paint"): stamp `value` at byte 0 and fill `rows` rows of
    /// `columns` pixels at the top-left with `pixel`.
    pub fn paint(&self, value: u64, columns: usize, rows: usize, pixel: u32) {
        unsafe {
            if IOSurfaceLock(self.0, 0, ptr::null_mut()) != KERN_SUCCESS {
                return;
            }
            let base = IOSurfaceGetBaseAddress(self.0) as *mut u8;
            let stride = self.bytes_per_row();
            for row in 0..rows.min(self.height()) {
                let line = base.add(row * stride) as *mut u32;
                for column in 0..columns.min(self.width()) {
                    line.add(column).write_volatile(pixel);
                }
            }
            (base as *mut u64).write_volatile(value);
            IOSurfaceUnlock(self.0, 0, ptr::null_mut());
        }
    }

    /// CPU read of the stamp at byte 0 (receiver side; proves it reads the producer's
    /// memory, not a copy).
    pub fn read_stamp(&self) -> Option<u64> {
        unsafe {
            if IOSurfaceLock(self.0, kIOSurfaceLockReadOnly, ptr::null_mut()) != KERN_SUCCESS {
                return None;
            }
            let base = IOSurfaceGetBaseAddress(self.0) as *const u64;
            let value = base.read_volatile();
            IOSurfaceUnlock(self.0, kIOSurfaceLockReadOnly, ptr::null_mut());
            Some(value)
        }
    }

    /// `true` when the surface's recorded creation properties say kIOSurfaceIsGlobal.
    /// (`IOSurfaceLookup` in the receiving process succeeds either way, so it is no test.)
    pub fn created_global(&self) -> bool {
        unsafe {
            let key_name = CString::new("CreationProperties").unwrap();
            let key = CFStringCreateWithCString(ptr::null(), key_name.as_ptr(), kCFStringEncodingUTF8);
            let created = IOSurfaceCopyValue(self.0, key);
            CFRelease(key);
            if created.is_null() {
                return false;
            }
            let mut global = false;
            if CFGetTypeID(created) == CFDictionaryGetTypeID() {
                let value = CFDictionaryGetValue(created, kIOSurfaceIsGlobal);
                if !value.is_null() {
                    if CFGetTypeID(value) == CFBooleanGetTypeID() {
                        global = CFBooleanGetValue(value) != 0;
                    } else if CFGetTypeID(value) == CFNumberGetTypeID() {
                        let mut number = 0i32;
                        CFNumberGetValue(value, kCFNumberSInt32Type, &mut number as *mut i32 as *mut c_void);
                        global = number != 0;
                    }
                }
            }
            CFRelease(created);
            global
        }
    }
}

/// Validates the IOSurface behind a received send right against its BUFFER_ADD. The
/// right is always deallocated; on success the surface is retained.
pub fn validate_surface(port: mach_port_t, add: &BufferAdd) -> Result<(Surface, HandleFacts), &'static str> {
    // Looking up a port that is not an IOSurface port returns NULL; it never crashes.
    let raw = unsafe { IOSurfaceLookupFromMachPort(port) };
    unsafe { mach_port_deallocate(mach_task_self(), port) };
    if raw.is_null() {
        return Err("not_an_iosurface");
    }
    let surface = Surface(raw);
    if add.storage != Storage::IoSurface {
        return Err("storage_mismatch");
    }
    let format = unsafe { IOSurfaceGetPixelFormat(raw) };
    let expected = match add.fourcc {
        wire::FOURCC_ARGB8888 | wire::FOURCC_XRGB8888 => PIXEL_FORMAT_BGRA,
        wire::FOURCC_ABGR8888 | wire::FOURCC_XBGR8888 => PIXEL_FORMAT_RGBA,
        _ => return Err("bad_format"),
    };
    let stride = add.planes[0].stride as usize;
    let ok = surface.width() == add.width as usize
        && surface.height() == add.height as usize
        && format == expected
        && unsafe { IOSurfaceGetPlaneCount(raw) } == 0
        && unsafe { IOSurfaceGetBytesPerElement(raw) } == 4
        && surface.bytes_per_row() == stride
        && surface.alloc_size() as u64 >= add.total_bytes;
    if !ok {
        return Err("surface_mismatch");
    }
    if surface.created_global() {
        return Err("global_surface");
    }
    // IOSurfaceGetAllocSize is what the surface pins; the receiver charges it and refuses
    // one much larger than the declared layout.
    let facts = HandleFacts::new(HandleKey(1, surface.id() as u64), surface.alloc_size() as u64);
    Ok((surface, facts))
}

// ---------------------------------------------------------------------------------------
// Ports and messages

/// Received message buffer, 8-byte aligned.
#[repr(C, align(8))]
pub struct ReceiveBuffer(pub [u8; RECEIVE_BUFFER]);

impl Default for ReceiveBuffer {
    fn default() -> Self {
        ReceiveBuffer([0; RECEIVE_BUFFER])
    }
}

pub enum Received {
    /// A well-formed message from the expected sender; the caller owns `ports`
    /// (send rights) and must consume or deallocate each.
    Message {
        envelope: Envelope,
        ports: Vec<mach_port_t>,
        bytes: usize,
    },
    /// The host's reply port died (kernel notification): the host crashed or exited.
    DeadName(mach_port_t),
    /// Dropped without effect: not from the expected sender (destroyed).
    Ignored(&'static str),
    /// Protocol error from the expected sender (destroyed): fail the channel.
    Fatal(&'static str),
    TimedOut,
}

pub fn allocate_receive_port(qlimit: u32) -> Result<mach_port_t, kern_return_t> {
    unsafe {
        let task = mach_task_self();
        let mut port: mach_port_t = MACH_PORT_NULL;
        let kr = mach_port_allocate(task, MACH_PORT_RIGHT_RECEIVE, &mut port);
        if kr != KERN_SUCCESS {
            return Err(kr);
        }
        set_qlimit(port, qlimit);
        Ok(port)
    }
}

pub fn set_qlimit(port: mach_port_t, qlimit: u32) {
    let limits = mach_port_limits_t { mpl_qlimit: qlimit };
    unsafe {
        mach_port_set_attributes(mach_task_self(), port, MACH_PORT_LIMITS_INFO, &limits as *const _ as *const i32, 1);
    }
}

/// Shell side: the private channel port sent in CONNECTED (as MAKE_SEND), replacing the
/// service port once the host connected.
pub fn private_port(qlimit: u32) -> Result<ReceiveRight, kern_return_t> {
    allocate_receive_port(qlimit).map(ReceiveRight)
}

/// An owned receive right: destroyed (its queue and every right queued in it, and every
/// sender's right turns into a dead name) when dropped.
#[derive(Debug)]
pub struct ReceiveRight(pub mach_port_t);

impl ReceiveRight {
    pub fn name(&self) -> mach_port_t {
        self.0
    }
    pub fn into_raw(self) -> mach_port_t {
        let name = self.0;
        std::mem::forget(self);
        name
    }
}

impl Drop for ReceiveRight {
    fn drop(&mut self) {
        destroy_receive_right(self.0);
    }
}

/// An owned send right (one user reference), deallocated when dropped.
#[derive(Debug)]
pub struct SendRight(pub mach_port_t);

impl SendRight {
    pub fn name(&self) -> mach_port_t {
        self.0
    }
    pub fn into_raw(self) -> mach_port_t {
        let name = self.0;
        std::mem::forget(self);
        name
    }
}

impl Drop for SendRight {
    fn drop(&mut self) {
        deallocate(self.0);
    }
}

/// Shell side: check in a fresh service name (engine-surface-v1 §Roles, unchanged).
pub fn check_in(name: &str) -> Result<mach_port_t, kern_return_t> {
    let c_name = CString::new(name).map_err(|_| -1)?;
    let mut port: mach_port_t = MACH_PORT_NULL;
    let kr = unsafe { bootstrap_check_in(bootstrap_port, c_name.as_ptr(), &mut port) };
    if kr != KERN_SUCCESS {
        return Err(kr);
    }
    set_qlimit(port, 1024);
    Ok(port)
}

pub fn look_up(name: &str) -> Result<mach_port_t, kern_return_t> {
    let c_name = CString::new(name).map_err(|_| -1)?;
    let mut port: mach_port_t = MACH_PORT_NULL;
    let kr = unsafe { bootstrap_look_up(bootstrap_port, c_name.as_ptr(), &mut port) };
    if kr != KERN_SUCCESS {
        return Err(kr);
    }
    Ok(port)
}

/// Requests a dead-name notification for `watched` (a send right) on `notify`.
pub fn watch_dead_name(watched: mach_port_t, notify: mach_port_t) -> Result<(), kern_return_t> {
    let mut previous: mach_port_t = MACH_PORT_NULL;
    let kr = unsafe {
        mach_port_request_notification(
            mach_task_self(),
            watched,
            MACH_NOTIFY_DEAD_NAME,
            0,
            notify,
            MACH_MSG_TYPE_MAKE_SEND_ONCE,
            &mut previous,
        )
    };
    if previous != MACH_PORT_NULL {
        unsafe { mach_port_deallocate(mach_task_self(), previous) };
    }
    if kr != KERN_SUCCESS {
        return Err(kr);
    }
    Ok(())
}

pub fn deallocate(port: mach_port_t) {
    if port != MACH_PORT_NULL {
        unsafe { mach_port_deallocate(mach_task_self(), port) };
    }
}

pub fn destroy_receive_right(port: mach_port_t) {
    if port != MACH_PORT_NULL {
        unsafe { mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1) };
    }
}

/// Inserts a send right for a receive right we own.
pub fn make_send(port: mach_port_t) -> kern_return_t {
    unsafe { mach_port_insert_right(mach_task_self(), port, port, MACH_MSG_TYPE_MAKE_SEND) }
}

/// Largest message [`send_raw`] builds (the receiver's buffer minus its audit trailer).
pub const MAX_SEND: usize = RECEIVE_BUFFER - AUDIT_TRAILER;

/// One outgoing message: wire bytes plus port descriptors (name, disposition).
///
/// Ownership on failure: a message that does not fit is refused before anything is
/// touched (the caller still owns every right). When the send times out the kernel has
/// already copied the rights in and hands them back (pseudo-receive); they are destroyed
/// here, so a right sent with MOVE_SEND is gone either way, as on success, and no extra
/// reference to `destination` or a MAKE_SEND port leaks.
pub fn send_raw(
    destination: mach_port_t,
    msgh_id: i32,
    payload: &[u8],
    ports: &[(mach_port_t, u32)],
    descriptor_type: u8,
    timeout_ms: u32,
) -> kern_return_t {
    let mut buffer = ReceiveBuffer::default();
    let complex = !ports.is_empty();
    let needed = HEADER + if complex { BODY + ports.len() * PORT_DESCRIPTOR } else { 0 } + payload.len();
    // Only what fits the buffer (negative tests do send more than MAX_DESCRIPTORS).
    if (needed + 3) & !3 > MAX_SEND {
        return MACH_SEND_TOO_LARGE;
    }
    let mut at = HEADER;
    if complex {
        let body = mach_msg_body_t { msgh_descriptor_count: ports.len() as u32 };
        unsafe { ptr::write_unaligned(buffer.0.as_mut_ptr().add(at) as *mut mach_msg_body_t, body) };
        at += BODY;
        for (name, disposition) in ports {
            let mut descriptor = mach_msg_port_descriptor_t::new(*name, *disposition);
            descriptor.type_ = descriptor_type;
            unsafe {
                ptr::write_unaligned(buffer.0.as_mut_ptr().add(at) as *mut mach_msg_port_descriptor_t, descriptor)
            };
            at += PORT_DESCRIPTOR;
        }
    }
    buffer.0[at..at + payload.len()].copy_from_slice(payload);
    let size = (at + payload.len() + 3) & !3;
    let header = mach_msg_header_t {
        msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | if complex { MACH_MSGH_BITS_COMPLEX } else { 0 },
        msgh_size: size as u32,
        msgh_remote_port: destination,
        msgh_local_port: MACH_PORT_NULL,
        msgh_voucher_port: MACH_PORT_NULL,
        msgh_id,
    };
    let kr = unsafe {
        ptr::write_unaligned(buffer.0.as_mut_ptr() as *mut mach_msg_header_t, header);
        mach_msg(
            buffer.0.as_mut_ptr() as *mut mach_msg_header_t,
            MACH_SEND_MSG | MACH_SEND_TIMEOUT,
            size as u32,
            0,
            MACH_PORT_NULL,
            timeout_ms,
            MACH_PORT_NULL,
        )
    };
    // Without MACH_SEND_INTERRUPT the kernel restarts interrupted sends itself, so a
    // timeout is the only failure that returns a pseudo-received message.
    if kr == MACH_SEND_TIMED_OUT {
        destroy(&mut buffer);
    }
    kr
}

/// Sends one wire message (never blocks longer than `timeout_ms`: the shell uses 0, a
/// host a bounded wait so a shell that stopped reading fails its send).
pub fn send(destination: mach_port_t, bytes: &[u8], ports: &[(mach_port_t, u32)], timeout_ms: u32) -> kern_return_t {
    let kind = u16::from_le_bytes([bytes[4], bytes[5]]);
    send_raw(destination, MSG_ID_BASE | kind as i32, bytes, ports, MACH_MSG_PORT_DESCRIPTOR as u8, timeout_ms)
}

fn destroy(buffer: &mut ReceiveBuffer) {
    unsafe { mach_msg_destroy(buffer.0.as_mut_ptr() as *mut mach_msg_header_t) };
}

/// An authenticated message whose descriptors passed the structural checks. The
/// caller owns `ports` (send rights) and must consume or deallocate each.
pub struct RawMessage {
    /// The sender's audit token (pin it at CONNECT, see [`Peer`]).
    pub audit: [u32; 8],
    pub msgh_id: i32,
    pub ports: Vec<mach_port_t>,
    pub payload_at: usize,
    pub size: usize,
}

pub enum RawReceived {
    Message(RawMessage),
    DeadName(mach_port_t),
    Ignored(&'static str),
    Fatal(&'static str),
    TimedOut,
}

/// Who may send on a port: the spawned pid until CONNECT, then the whole audit token
/// that CONNECT arrived with (auid, euid, egid, ruid, rgid, pid, asid, pid version), so a
/// recycled pid, or the same pid after exec of another image under another
/// identity, is not the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    pub pid: u32,
    pub audit: Option<[u32; 8]>,
}

impl From<u32> for Peer {
    fn from(pid: u32) -> Peer {
        Peer { pid, audit: None }
    }
}

impl Peer {
    pub fn pinned(audit: [u32; 8]) -> Peer {
        Peer { pid: audit[5], audit: Some(audit) }
    }
    fn accepts(&self, audit: &[u32; 8]) -> bool {
        match &self.audit {
            Some(pinned) => pinned == audit,
            None => audit[5] == self.pid,
        }
    }
}

/// Receives one message on `port` and authenticates it: the audit trailer matches
/// `expected` (else destroyed and ignored), no reply or voucher right, only 1..4
/// port descriptors carrying send rights (anything else is destroyed and fatal).
pub fn receive_raw(
    port: mach_port_t,
    buffer: &mut ReceiveBuffer,
    expected: impl Into<Peer>,
    timeout_ms: u32,
) -> RawReceived {
    let expected = expected.into();
    let kr = unsafe {
        mach_msg(
            buffer.0.as_mut_ptr() as *mut mach_msg_header_t,
            RECEIVE_OPTIONS,
            0,
            RECEIVE_BUFFER as u32,
            port,
            timeout_ms,
            MACH_PORT_NULL,
        )
    };
    if kr == MACH_RCV_TIMED_OUT {
        return RawReceived::TimedOut;
    }
    if kr == MACH_RCV_TOO_LARGE {
        // Without MACH_RCV_LARGE the kernel already destroyed it; sender unknown.
        return RawReceived::Ignored("too_large");
    }
    if kr != KERN_SUCCESS {
        return RawReceived::Fatal("receive_failed");
    }
    let header: mach_msg_header_t = unsafe { ptr::read_unaligned(buffer.0.as_ptr() as *const mach_msg_header_t) };
    let size = header.msgh_size as usize;
    let trailer_at = (size + 3) & !3;
    if size < HEADER || trailer_at + AUDIT_TRAILER > RECEIVE_BUFFER {
        destroy(buffer);
        return RawReceived::Ignored("bad_size");
    }
    let trailer: mach_msg_audit_trailer_t =
        unsafe { ptr::read_unaligned(buffer.0.as_ptr().add(trailer_at) as *const mach_msg_audit_trailer_t) };
    if trailer.msgh_trailer_type != MACH_MSG_TRAILER_FORMAT_0 || (trailer.msgh_trailer_size as usize) < AUDIT_TRAILER {
        destroy(buffer);
        return RawReceived::Fatal("no_audit_trailer");
    }
    let audit = trailer.msgh_audit.val;
    let sender = audit[5];
    if header.msgh_id == MACH_NOTIFY_DEAD_NAME {
        // Only the kernel (audit pid 0) sends notifications.
        if sender != 0 || size < HEADER + 12 || header.msgh_bits & MACH_MSGH_BITS_COMPLEX != 0 {
            destroy(buffer);
            return RawReceived::Ignored("forged_notification");
        }
        // mach_dead_name_notification_t: header, NDR record (8 bytes), not_port.
        let dead = u32::from_le_bytes(buffer.0[HEADER + 8..HEADER + 12].try_into().unwrap());
        // The notification carries one user reference on the dead name.
        deallocate(dead);
        return RawReceived::DeadName(dead);
    }
    if !expected.accepts(&audit) {
        destroy(buffer);
        return RawReceived::Ignored("wrong_sender");
    }
    // From here on the sender is authenticated: every malformation is fatal.
    if header.msgh_remote_port != MACH_PORT_NULL || header.msgh_voucher_port != MACH_PORT_NULL {
        destroy(buffer);
        return RawReceived::Fatal("unexpected_reply_right");
    }
    let complex = header.msgh_bits & MACH_MSGH_BITS_COMPLEX != 0;
    let mut at = HEADER;
    let mut ports = Vec::new();
    if complex {
        if size < HEADER + BODY {
            destroy(buffer);
            return RawReceived::Fatal("bad_size");
        }
        let count = u32::from_le_bytes(buffer.0[at..at + 4].try_into().unwrap()) as usize;
        at += BODY;
        if count == 0 || count > MAX_DESCRIPTORS {
            destroy(buffer);
            return RawReceived::Fatal("descriptor_count");
        }
        for _ in 0..count {
            if at + PORT_DESCRIPTOR > size {
                destroy(buffer);
                return RawReceived::Fatal("bad_size");
            }
            let descriptor: mach_msg_port_descriptor_t =
                unsafe { ptr::read_unaligned(buffer.0.as_ptr().add(at) as *const mach_msg_port_descriptor_t) };
            // OOL memory, OOL ports and guarded descriptors are never accepted.
            if descriptor.type_ as u32 != MACH_MSG_PORT_DESCRIPTOR {
                destroy(buffer);
                return RawReceived::Fatal("bad_descriptor_type");
            }
            // Only a send right (sent MOVE_SEND/COPY_SEND/MAKE_SEND); never receive or
            // send-once rights.
            if descriptor.disposition as u32 != MACH_MSG_TYPE_MOVE_SEND {
                destroy(buffer);
                return RawReceived::Fatal("bad_disposition");
            }
            if descriptor.name == MACH_PORT_NULL || descriptor.name == u32::MAX {
                destroy(buffer);
                return RawReceived::Fatal("null_port");
            }
            ports.push(descriptor.name);
            at += PORT_DESCRIPTOR;
        }
    }
    RawReceived::Message(RawMessage { audit, msgh_id: header.msgh_id, ports, payload_at: at, size })
}

/// Decodes an authenticated message as engine-surface-v2: wire validation, direction,
/// `msgh_id` consistency and the exact handle count. Destroys the message on error.
pub fn decode_raw(
    buffer: &mut ReceiveBuffer,
    raw: &RawMessage,
    direction: Direction,
) -> Result<Envelope, &'static str> {
    let envelope = match wire::decode_from(&buffer.0[raw.payload_at..raw.size], direction) {
        Ok(envelope) => envelope,
        Err(error) => {
            destroy(buffer);
            return Err(error.0);
        }
    };
    if raw.msgh_id != MSG_ID_BASE | envelope.msg.kind() as i32 {
        destroy(buffer);
        return Err("msgh_id_mismatch");
    }
    match wire::expected_handles(&envelope.msg, Platform::Mach) {
        Ok(count) if count == raw.ports.len() => Ok(envelope),
        Ok(_) => {
            destroy(buffer);
            Err("handle_count")
        }
        Err(error) => {
            destroy(buffer);
            Err(error.0)
        }
    }
}

/// Receives and validates one engine-surface-v2 message on `port`.
///
/// `expected`: the only sender whose messages are processed (audit trailer);
/// `direction`: the only wire direction accepted on this port.
pub fn receive(
    port: mach_port_t,
    buffer: &mut ReceiveBuffer,
    expected: impl Into<Peer>,
    direction: Direction,
    timeout_ms: u32,
) -> Received {
    let raw = match receive_raw(port, buffer, expected, timeout_ms) {
        RawReceived::Message(raw) => raw,
        RawReceived::DeadName(name) => return Received::DeadName(name),
        RawReceived::Ignored(reason) => return Received::Ignored(reason),
        RawReceived::Fatal(reason) => return Received::Fatal(reason),
        RawReceived::TimedOut => return Received::TimedOut,
    };
    match decode_raw(buffer, &raw, direction) {
        Ok(envelope) => Received::Message { envelope, ports: raw.ports, bytes: raw.size },
        Err(reason) => Received::Fatal(reason),
    }
}

/// Releases every right a received message carries (after a rejection).
pub fn destroy_received(buffer: &mut ReceiveBuffer) {
    destroy(buffer);
}

pub fn token_from_hex(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, chunk) in hex.as_bytes().chunks(2).enumerate() {
        out[index] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
    }
    Some(out)
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    unsafe { libc::arc4random_buf(out.as_mut_ptr() as *mut c_void, N) };
    out
}
