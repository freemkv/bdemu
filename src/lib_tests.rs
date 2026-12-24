use super::sg::SgIoHdr;
use super::{Emulation, profile_base, sg_io, start};
use std::os::fd::AsRawFd;
use std::path::PathBuf;

#[test]
fn only_an_unset_profile_turns_emulation_off() {
    assert!(matches!(start(None), Emulation::Off));
    for unusable in ["", "/nonexistent-bdemu/profile", "/dev/null"] {
        let state = start(Some(unusable.into()));
        assert!(matches!(state, Emulation::Unusable), "{unusable:?}");
    }
}

// /dev/null takes no SCSI command, so one that is forwarded to it comes back as ENOTTY.
#[test]
fn an_unusable_profile_fails_scsi_commands_instead_of_forwarding_them() {
    let null = std::fs::File::open("/dev/null").unwrap();
    let mut hdr: SgIoHdr = unsafe { std::mem::zeroed() };
    let mut errno = |emulation: &Emulation| {
        let ret = unsafe { sg_io(emulation, null.as_raw_fd(), (&raw mut hdr).cast()) };
        let errno = std::io::Error::last_os_error().raw_os_error();
        assert_eq!(ret, -1);
        errno
    };
    assert_eq!(errno(&Emulation::Off), Some(libc::ENOTTY));
    assert_eq!(errno(&Emulation::Unusable), Some(libc::EIO));
}

#[test]
fn profile_base_maps_a_bare_json_filename_to_cwd() {
    assert_eq!(profile_base("profile.json"), PathBuf::from("."));
}

#[test]
fn profile_base_uses_a_json_profiles_parent_dir() {
    assert_eq!(
        profile_base("/nonexistent-bdemu/profiles/drive.json"),
        PathBuf::from("/nonexistent-bdemu/profiles")
    );
}

#[test]
fn profile_base_keeps_a_profile_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert_eq!(profile_base(dir.to_str().unwrap()), dir);
}
