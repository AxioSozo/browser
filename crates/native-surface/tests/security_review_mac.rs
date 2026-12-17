//! Security review of engine-surface-v2 (docs/native/reviews/surface-v2-security.md):
//! macOS transport (Mach, IOSurface, real-time receive thread).
//!
//! The M2 flood test failed at 97e154638 (69% of a core at real-time priority) and passes
//! since the fix round (message budget, per-period CPU cap). Since fix round 2 the loop
//! has no cap of its own: the cap is charged by the library's `ShellPort` receive, so the
//! test fails again if the library stops enforcing it. `lookup_helper` is ignored because
//! it is the child process of another test.
//! Run with `--test-threads=1`: the Mach tests share one port namespace.
#![cfg(target_os = "macos")]

use std::ffi::{c_void, CString};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use mach2::message::{MACH_MSG_TYPE_MAKE_SEND, MACH_SEND_TIMED_OUT};
use mach2::port::{mach_port_t, MACH_PORT_NULL};
use native_surface::mach::*;
use native_surface::mach_shell::ShellPort;
use native_surface::outbox::Outbox;
use native_surface::state::{Limits, Receiver};
use native_surface::wire::*;

type CFTypeRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFRelease(cf: CFTypeRef);
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFStringCreateWithCString(allocator: CFTypeRef, value: *const i8, encoding: u32) -> CFTypeRef;
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceLookup(id: u32) -> *mut c_void;
    fn IOSurfaceSetValue(surface: *mut c_void, key: CFTypeRef, value: CFTypeRef);
    fn IOSurfaceRemoveValue(surface: *mut c_void, key: CFTypeRef);
}

unsafe extern "C" {
    fn thread_info(thread: u32, flavor: u32, info: *mut i32, count: *mut u32) -> i32;
    fn mach_thread_self() -> u32;
}

fn cf_string(text: &str) -> CFTypeRef {
    let c_text = CString::new(text).unwrap();
    unsafe { CFStringCreateWithCString(std::ptr::null(), c_text.as_ptr(), 0x0800_0100) }
}

fn add_for(surface: &Surface) -> BufferAdd {
    let stride = surface.bytes_per_row() as u32;
    let mut planes = [Plane::default(); MAX_PLANES];
    planes[0] = Plane { offset: 0, stride };
    BufferAdd {
        target: 1,
        total_bytes: stride as u64 * surface.height() as u64,
        modifier: MODIFIER_LINEAR,
        buffer_id: 1,
        width: surface.width() as u32,
        height: surface.height() as u32,
        fourcc: FOURCC_ARGB8888,
        role: Role::Content,
        storage: Storage::IoSurface,
        plane_count: 1,
        color: ColorSpace::Srgb,
        alpha: AlphaMode::Premultiplied,
        planes,
    }
}

/// Claim checked (holds at 97e154638): `validate_surface` reads the global flag from the
/// surface's "CreationProperties" value. Any holder of a surface can write its value
/// dictionary, so the review tried to hide the flag the way a host could, by overwriting
/// and by removing that key before sending the port. The kernel keeps the creation
/// properties apart from user values: the global surface is still rejected.
#[test]
fn a_host_cannot_hide_the_global_flag() {
    let surface = Surface::create(64, 32, PIXEL_FORMAT_BGRA, true).expect("IOSurfaceCreate");
    let add = add_for(&surface);
    assert_eq!(
        validate_surface(surface.make_port(), &add).err(),
        Some("global_surface"),
        "baseline: a global surface is rejected"
    );

    let key = cf_string("CreationProperties");
    let empty = unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    unsafe { IOSurfaceSetValue(surface.raw(), key, empty) };
    let after_set = validate_surface(surface.make_port(), &add).map(|_| ());
    unsafe { IOSurfaceRemoveValue(surface.raw(), key) };
    let after_remove = validate_surface(surface.make_port(), &add).map(|_| ());
    unsafe {
        CFRelease(empty);
        CFRelease(key);
    }
    println!("global flag after IOSurfaceSetValue: {after_set:?}; after IOSurfaceRemoveValue: {after_remove:?}");
    assert_eq!(after_set, Err("global_surface"), "overwriting CreationProperties hid the global flag");
    assert_eq!(after_remove, Err("global_surface"), "removing CreationProperties hid the global flag");
}

/// Contract 16: "global IOSurfaces are rejected, so no other process of the user can look
/// up web pixels by ID". Checked from a process that never received the surface's port:
/// a non-global surface must not be found by its ID. The global result is printed (it
/// tells whether the flag still means anything on this macOS).
#[test]
fn another_process_cannot_look_up_a_non_global_surface_by_id() {
    let private = Surface::create(64, 32, PIXEL_FORMAT_BGRA, false).expect("IOSurfaceCreate");
    let global = Surface::create(64, 32, PIXEL_FORMAT_BGRA, true).expect("IOSurfaceCreate");
    private.paint(0x5ec2e7, 8, 8, 0xff00_00ff);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lookup_helper", "--ignored", "--nocapture", "--test-threads=1"])
        .env("REVIEW_LOOKUP_IDS", format!("{},{}", private.id(), global.id()))
        .output()
        .expect("spawn helper");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let found = |id: u32| {
        // With --nocapture the first line follows "test lookup_helper ... " on one line.
        let marker = format!("LOOKUP {id} ");
        text.lines()
            .find_map(|line| line.find(&marker).map(|at| line[at + marker.len()..].trim() == "found"))
            .unwrap_or_else(|| panic!("helper printed nothing for {id}: {text}"))
    };
    println!(
        "cross-process IOSurfaceLookup: non-global found={}, global found={}",
        found(private.id()),
        found(global.id())
    );
    assert!(!found(private.id()), "an unrelated process looked up a non-global surface by ID");
}

#[test]
#[ignore = "child process of another_process_cannot_look_up_a_non_global_surface_by_id"]
fn lookup_helper() {
    let Ok(ids) = std::env::var("REVIEW_LOOKUP_IDS") else {
        return;
    };
    for id in ids.split(',').filter_map(|id| id.parse::<u32>().ok()) {
        let surface = unsafe { IOSurfaceLookup(id) };
        println!("LOOKUP {id} {}", if surface.is_null() { "none" } else { "found" });
        if !surface.is_null() {
            unsafe { CFRelease(surface as CFTypeRef) };
        }
    }
}

/// Current scheduler priority of the calling thread (THREAD_EXTENDED_INFO pth_curpri).
fn current_priority() -> i32 {
    let mut info = [0i32; 28];
    let mut count = 28u32;
    let kr = unsafe { thread_info(mach_thread_self(), 5, info.as_mut_ptr(), &mut count) };
    assert_eq!(kr, 0, "thread_info");
    info[9]
}

/// One flood experiment: a sender thread floods valid HEARTBEATs at a real-time receive
/// thread for `SECONDS`. The receive loop is the naive one the M2 reproducer had: it reads
/// through the library's [`ShellPort`] and hands every message to the receiver, with no
/// CPU cap of its own and no cleanup after a failure (it keeps polling). Whatever bounds
/// the thread is in the library: the receiver's message budget and the port's per-period
/// CPU cap, charged on every receive. `stranger`: the messages come from a process that is
/// not the host, before any CONNECT (the port drops them unseen by the receiver; no budget
/// can fail the channel). Returns the receive thread's CPU share.
fn flood(stranger: bool) -> f64 {
    const SECONDS: u64 = 2;
    const PERIOD: u64 = 8_333_333;
    const BUDGET: u64 = 500_000;
    let service = allocate_receive_port(1024).unwrap();
    assert_eq!(make_send(service), 0);
    let me = std::process::id();
    let host = if stranger { me + 1 } else { me };
    let mut rx = Receiver::new(Limits::default(), [3; 32], host, CAPS_MASK);
    let mut shell = ShellPort::new(service, host, PERIOD, BUDGET);
    let mut actions = Vec::new();
    let mut buffer = Box::<ReceiveBuffer>::default();

    // The host connects for real (§3.1): CONNECT with its reply port to the service name,
    // CONNECTED back with the private port, which it then floods.
    let (target, reply) = if stranger {
        (service, MACH_PORT_NULL)
    } else {
        let reply = allocate_receive_port(16).unwrap();
        let connect = Msg::Connect(Connect {
            token: [3; 32],
            host_pid: me,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        });
        assert_eq!(
            send(service, encode(1, &connect).unwrap().as_bytes(), &[(reply, MACH_MSG_TYPE_MAKE_SEND)], 1000),
            0
        );
        let Received::Message { envelope, ports, .. } = shell.receive(&mut buffer, 1000) else {
            panic!("CONNECT not received");
        };
        let mut outbox = Outbox::new(256);
        shell.accept(&mut rx, &envelope, ports, now_ns(), &mut outbox, &mut actions).expect("handshake");
        let Received::Message { ports, .. } = receive(reply, &mut buffer, me, Direction::ShellToHost, 1000) else {
            panic!("CONNECTED not received");
        };
        assert_eq!(ports.len(), 1, "CONNECTED carries the private port");
        assert!(receive_right_gone(service), "the service port outlived CONNECTED");
        (ports[0], reply)
    };

    let stop = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicU64::new(0));
    let sender = {
        let (stop, sent) = (stop.clone(), sent.clone());
        std::thread::spawn(move || {
            let mut seq = 1u64;
            while !stop.load(Ordering::Relaxed) {
                seq += 1;
                let beat = Msg::Heartbeat(Heartbeat { sequence: seq, host_time_ns: 0 });
                // Short timeout so the sender notices `stop` while the receiver sleeps.
                match send(target, encode(seq, &beat).unwrap().as_bytes(), &[], 20) {
                    0 => {
                        sent.fetch_add(1, Ordering::Relaxed);
                    }
                    MACH_SEND_TIMED_OUT => {}
                    _ => break, // the shell destroyed the channel
                }
            }
        })
    };

    let normal_priority = current_priority();
    assert!(set_time_constraint(PERIOD, BUDGET, PERIOD), "time-constraint policy refused");
    let rt_priority = current_priority();
    let (start, cpu_start) = (now_ns(), thread_cpu_ns());
    let (mut received, mut ignored, mut closed_polls) = (0u64, 0u64, 0u64);
    let mut failure = None;
    let (mut lowest, mut highest) = (i32::MAX, i32::MIN);
    while now_ns() - start < SECONDS * 1_000_000_000 {
        match shell.receive(&mut buffer, 10) {
            Received::Message { envelope, .. } => {
                received += 1;
                if let Err(reason) = shell.deliver(&mut rx, &envelope, None, now_ns(), &mut actions) {
                    failure.get_or_insert(reason);
                }
            }
            Received::Ignored(_) => ignored += 1,
            Received::TimedOut | Received::DeadName(_) => {}
            // The port is closed after the failure; a naive loop keeps asking.
            Received::Fatal(_) => closed_polls += 1,
        }
        if (received + ignored + closed_polls) % 1024 == 0 {
            let priority = current_priority();
            lowest = lowest.min(priority);
            highest = highest.max(priority);
        }
    }
    let wall = (now_ns() - start) as f64;
    let cpu = (thread_cpu_ns() - cpu_start) as f64;
    stop.store(true, Ordering::Relaxed);
    let (share_cap, throttled) = (shell.cap_share(), shell.throttled());
    drop(shell); // destroys the receive rights: a sender waiting on a full queue fails
    sender.join().unwrap();
    deallocate(target);
    if reply != MACH_PORT_NULL {
        destroy_receive_right(reply);
    }
    let share = cpu / wall;
    println!(
        "{{\"experiment\":\"rt_flood\",\"stranger\":{stranger},\"seconds\":{SECONDS},\"sent\":{},\"received\":{received},\"ignored\":{ignored},\"closed_polls\":{closed_polls},\"failure\":{:?},\"receive_thread_cpu_share\":{share:.3},\"cap_share\":{share_cap:.3},\"throttled_periods\":{throttled},\"priority_before_policy\":{normal_priority},\"priority_with_policy\":{rt_priority},\"priority_during_flood\":[{lowest},{highest}]}}",
        sent.load(Ordering::Relaxed),
        failure.map(|f| f.0).unwrap_or(""),
    );
    if !stranger {
        assert_eq!(failure, Some(native_surface::state::Failure("flood")), "the host's flood was not fatal");
        assert!(closed_polls > 0, "the loop never saw the closed port");
    }
    share
}

/// The test's service port has no bootstrap name, so "gone" means this task no longer
/// holds its receive right (the name is a dead name now).
fn receive_right_gone(service: mach_port_t) -> bool {
    port_refs(service, mach2::port::MACH_PORT_RIGHT_RECEIVE) != 1
}

/// M2. A real-time receive thread must not be held by a host's flood: the message budget
/// fails the channel (contract 7.4), and the shell stops reading it.
#[test]
#[cfg_attr(
    not(feature = "timing-tests"),
    ignore = "timing-sensitive (thread CPU share against the wall clock): cargo test -p native-surface --features timing-tests"
)]
fn a_flood_cannot_hold_the_real_time_receive_thread() {
    let _lock = native_surface_test_lock();
    let share = flood(false);
    assert!(share <= 0.25, "the receive thread spent {:.0}% of a core serving a host's flood", share * 100.0);
}

/// M2. Before CONNECT any same-user process can send to the service name, and the
/// transport drops its messages without failing the channel: the per-period CPU cap is
/// what bounds the real-time thread then.
#[test]
#[cfg_attr(
    not(feature = "timing-tests"),
    ignore = "timing-sensitive (thread CPU share against the wall clock): cargo test -p native-surface --features timing-tests"
)]
fn a_strangers_flood_cannot_hold_the_real_time_receive_thread() {
    let _lock = native_surface_test_lock();
    let share = flood(true);
    assert!(share <= 0.25, "the receive thread spent {:.0}% of a core serving a stranger's flood", share * 100.0);
}

/// The flood tests measure CPU shares; running them side by side would measure each other.
fn native_surface_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
