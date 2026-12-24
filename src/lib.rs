// bdemu — Blu-ray Drive Emulator (MIT — freemkv project)
// LD_PRELOAD entry point — intercepts ioctl(SG_IO) calls

mod control;
mod profile;
mod scsi;
mod sg;

// Terminal-escape sanitiser for untrusted profile text, shared with control.rs
// and the CLI binary through the same `#[path]` mechanism.
#[path = "sanitize.rs"]
mod sanitize;
use sanitize::sanitize_for_terminal;

use once_cell::sync::Lazy;
use profile::LoadedProfile;
use sg::{SG_IO, SgIoHdr};
use std::sync::{Arc, Mutex};

struct State {
    profile: Arc<Mutex<LoadedProfile>>,
    #[allow(dead_code)] // kept alive for the control socket listener thread
    emu_state: Arc<Mutex<control::EmulatorState>>,
}

/// What the shim does with SCSI commands, decided once per process.
enum Emulation {
    /// `BDEMU_PROFILE` is not set: commands go to the real device.
    Off,
    /// A profile was asked for but it, or the disc named with it, cannot be emulated: commands
    /// fail. Forwarding them would run them on a real drive.
    Unusable,
    On(State),
}

static STATE: Lazy<Emulation> = Lazy::new(|| start(std::env::var_os("BDEMU_PROFILE")));

fn start(profile: Option<std::ffi::OsString>) -> Emulation {
    let Some(path) = profile else {
        eprintln!("bdemu: BDEMU_PROFILE not set");
        return Emulation::Off;
    };
    // Lossy: a path that is not UTF-8 is then not found, which is refused like any other.
    let path = path.to_string_lossy();

    let Some(loaded) = LoadedProfile::load(&path) else {
        eprintln!("bdemu: cannot emulate this profile; every SCSI command will fail");
        return Emulation::Unusable;
    };

    let has_disc = loaded.has_disc();
    let disc_name = profile::disc_from_env();

    eprintln!(
        "bdemu: loaded '{}' ({} features, {} read_bufs, disc={})",
        sanitize_for_terminal(&loaded.name),
        loaded.features.len(),
        loaded.read_bufs.len(),
        if has_disc { "yes" } else { "no" }
    );

    // The control socket joins "discs" onto profile_dir as a base directory,
    // so when the profile is a JSON file we store its parent directory
    // (otherwise load/list-discs would build a bogus nested path and fail).
    let profile_base = profile_base(&path);

    let profile = Arc::new(Mutex::new(loaded));
    let emu_state = Arc::new(Mutex::new(control::EmulatorState {
        profile_dir: profile_base,
        // A single DiscState enum keeps "loaded" and the name in sync by type.
        // Startup with a disc present but BDEMU_DISC unset is Loaded(None),
        // which cmd_status renders as "loaded (unknown)".
        disc: if has_disc {
            control::DiscState::Loaded(disc_name)
        } else {
            control::DiscState::Empty
        },
    }));

    // Start control socket listener
    control::start_listener(Arc::clone(&profile), Arc::clone(&emu_state));

    Emulation::On(State { profile, emu_state })
}

// Base directory the control socket joins "discs" onto: the profile dir
// itself, or a JSON profile's parent ("." for a bare filename).
fn profile_base(path: &str) -> std::path::PathBuf {
    let p = std::path::PathBuf::from(path);
    if p.is_dir() {
        p
    } else {
        // A bare filename yields parent "" (never None), which would diverge
        // from "./discs" after a chdir. Map empty parent to ".".
        match p.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => std::path::PathBuf::from("."),
        }
    }
}

type RealIoctl = unsafe extern "C" fn(libc::c_int, libc::c_ulong, ...) -> libc::c_int;

// Hold an Option so a failed dlsym does not panic! out of a Lazy that is
// forced from inside the exported `extern "C" fn ioctl` (which would unwind
// across the C boundary — UB under the default panic=unwind).
static REAL_IOCTL: Lazy<Option<RealIoctl>> = Lazy::new(|| unsafe {
    let ptr = libc::dlsym(libc::RTLD_NEXT, c"ioctl".as_ptr());
    if ptr.is_null() {
        eprintln!("bdemu: cannot find real ioctl");
        return None;
    }
    Some(std::mem::transmute::<*mut libc::c_void, RealIoctl>(ptr))
});

// Forward to the real libc `ioctl`, or fail with EINVAL if dlsym never found
// it. Never panics. Safety: same contract as libc `ioctl` — `arg` must be
// valid for `request`.
unsafe fn forward_ioctl(
    fd: libc::c_int,
    request: libc::c_ulong,
    arg: *mut libc::c_void,
) -> libc::c_int {
    match *REAL_IOCTL {
        Some(real) => unsafe { real(fd, request, arg) },
        // dlsym never found the real ioctl: fail with EINVAL rather than a stale errno.
        None => fail_with(libc::EINVAL),
    }
}

// A failed ioctl: -1 with `errno` set. The shim ships as a Linux .so; the cfg just keeps the
// non-Linux precommit build (macOS) compiling with its errno accessor.
fn fail_with(errno: libc::c_int) -> libc::c_int {
    unsafe {
        #[cfg(target_os = "linux")]
        {
            *libc::__errno_location() = errno;
        }
        #[cfg(not(target_os = "linux"))]
        {
            *libc::__error() = errno;
        }
    }
    -1
}

/// # Safety
/// Called by the dynamic linker as an LD_PRELOAD ioctl intercept.
/// `arg` must be a valid pointer to an `SgIoHdr` when `request` is `SG_IO`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ioctl(
    fd: libc::c_int,
    request: libc::c_ulong,
    arg: *mut libc::c_void,
) -> libc::c_int {
    // Rust 2024: unsafe fn body is not implicitly unsafe; each call-site
    // needs its own `unsafe { }` block.
    if request != SG_IO || arg.is_null() {
        return unsafe { forward_ioctl(fd, request, arg) };
    }
    unsafe { sg_io(&STATE, fd, arg) }
}

// One SG_IO command. Safety: `arg` must point to a valid `SgIoHdr`.
unsafe fn sg_io(emulation: &Emulation, fd: libc::c_int, arg: *mut libc::c_void) -> libc::c_int {
    let state = match emulation {
        Emulation::On(state) => state,
        // Whatever `fd` is: a working profile answers SG_IO on every device, too.
        Emulation::Unusable => return fail_with(libc::EIO),
        Emulation::Off => return unsafe { forward_ioctl(fd, SG_IO, arg) },
    };

    // This cdylib builds panic=unwind, so catch_unwind is the SOLE guard against
    // UB from a panic crossing this `extern "C"` boundary — do not remove it.
    // The compile_error below fails the build (not silently) if that ever flips.
    #[cfg(panic = "abort")]
    compile_error!(
        "bdemu requires panic=unwind: the extern \"C\" ioctl catch_unwind is the sole UB guard"
    );
    let arg_addr = arg as usize;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Recover the poisoned guard rather than unwrapping: a panic in any
        // other lock holder (control socket, a prior handler) must not wedge
        // every subsequent ioctl.
        let guard = state
            .profile
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hdr = unsafe { &mut *(arg_addr as *mut SgIoHdr) };
        scsi::handle_scsi(hdr, &guard);
    }));

    if result.is_err() {
        // Best-effort: surface a CHECK CONDITION / HARDWARE ERROR to the host
        // so the caller sees a SCSI failure rather than corrupt/stale data.
        let hdr = unsafe { &mut *(arg as *mut SgIoHdr) };
        // Clear first: set_check_condition only touches status/masked_status/sense,
        // leaving resid/host_status/driver_status/sb_len_wr untouched. If the panic
        // fired before handle_scsi's own clear_status(), those could hold stale data.
        hdr.clear_status();
        hdr.set_check_condition(0x04, 0x44, 0x00); // HARDWARE ERROR / INTERNAL TARGET FAILURE
    }
    0
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
