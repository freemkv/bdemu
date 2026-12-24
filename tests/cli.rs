// End-to-end tests of the `bdemu` CLI binary: exit codes and output of every
// subcommand, with a fake control socket standing in for a running emulator.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_bdemu");

/// A per-test scratch directory under the crate's `target/`.
fn scratch(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-scratch")
        .join(format!("cli_{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// Run `bdemu` with `runtime` as XDG_RUNTIME_DIR (or unset), in `cwd`.
fn bdemu_in(args: &[&str], runtime: Option<&Path>, cwd: &Path) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("BDEMU_INSTANCE")
        .env_remove("BDEMU_DISC");
    match runtime {
        Some(dir) => cmd.env("XDG_RUNTIME_DIR", dir),
        None => cmd.env_remove("XDG_RUNTIME_DIR"),
    };
    cmd.output().expect("spawn bdemu")
}

fn bdemu(args: &[&str]) -> Output {
    bdemu_in(args, None, Path::new(env!("CARGO_MANIFEST_DIR")))
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn no_subcommand_is_a_usage_error() {
    let o = bdemu(&[]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stdout(&o).contains("Commands:"), "usage must be shown");
}

#[test]
fn help_prints_usage_and_succeeds() {
    for flag in ["help", "-h", "--help"] {
        let o = bdemu(&[flag]);
        assert_eq!(o.status.code(), Some(0), "{flag}");
        assert!(stdout(&o).contains("Commands:"), "{flag}");
    }
}

#[test]
fn unknown_subcommand_fails() {
    let o = bdemu(&["bogus"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("Unknown command: bogus"));
}

// --- validate ---

/// A complete profile: 96-byte INQUIRY, the three required features (the
/// serial a bare 4-byte header, the firmware feature carrying a date).
fn write_profile(dir: &Path, inquiry_len: usize) {
    std::fs::write(dir.join("drive.toml"), "[drive]\nproduct = \"X\"\n").unwrap();
    let mut inq = vec![b' '; inquiry_len];
    if inquiry_len >= 32 {
        inq[8..12].copy_from_slice(b"ACME");
        inq[16..21].copy_from_slice(b"DRIVE");
    }
    std::fs::write(dir.join("inquiry.bin"), inq).unwrap();
    std::fs::write(dir.join("gc_0000.bin"), [0u8; 8]).unwrap();
    std::fs::write(dir.join("gc_0108.bin"), [0x01, 0x08, 0x00, 0x00]).unwrap();
    std::fs::write(dir.join("gc_010c.bin"), b"\x01\x0c\x00\x0820240131").unwrap();
}

#[test]
fn validate_without_a_dir_is_a_usage_error() {
    let o = bdemu(&["validate"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("Usage: bdemu validate"));
}

#[test]
fn validate_reports_a_complete_profile() {
    let dir = scratch("validate_good");
    write_profile(&dir, 96);
    let o = bdemu(&["validate", dir.to_str().unwrap()]);
    let out = stdout(&o);
    assert_eq!(o.status.code(), Some(0), "{out}");
    assert!(
        out.contains("✓ inquiry.bin (96 bytes) — ACME DRIVE"),
        "{out}"
    );
    assert!(
        out.contains("✓ gc_0108.bin (0x0108 Serial Number, 4 bytes)\n"),
        "a header-only serial gets no annotation: {out}"
    );
    assert!(
        out.contains("(0x010C Firmware Information, 12 bytes) — date: 20240131"),
        "{out}"
    );
    assert!(out.contains("✓ 3 total features"), "{out}");
    assert!(out.contains("Profile OK (1 warnings)"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn validate_warns_on_a_short_inquiry() {
    let dir = scratch("validate_short_inq");
    write_profile(&dir, 10);
    let o = bdemu(&["validate", dir.to_str().unwrap()]);
    let out = stdout(&o);
    assert_eq!(o.status.code(), Some(0), "{out}");
    assert!(
        out.contains("⚠ inquiry.bin (10 bytes, expected 96)"),
        "{out}"
    );
    assert!(out.contains("Profile OK (2 warnings)"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn validate_fails_an_incomplete_profile() {
    let dir = scratch("validate_bad");
    let o = bdemu(&["validate", dir.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stdout(&o).contains("Profile INCOMPLETE"));
    let _ = std::fs::remove_dir_all(&dir);
}

// --- run ---

#[test]
fn run_requires_a_profile() {
    let o = bdemu(&["run", "--", "true"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("--profile <dir> is required"));
}

#[test]
fn run_rejects_a_flag_missing_its_value() {
    let o = bdemu(&["run", "--profile"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("missing --profile value"));
}

#[test]
fn run_requires_a_command() {
    for args in [
        &["run", "--profile", "p"][..],
        &["run", "--profile", "p", "--"][..],
    ] {
        let o = bdemu(args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(
            stderr(&o).contains("no command specified"),
            "{args:?}: {}",
            stderr(&o)
        );
    }
}

static LIB_IN_USE: Mutex<()> = Mutex::new(());

/// The libbdemu.so `bdemu run` finds. If the real one isn't built, a placeholder (ld.so ignores
/// it) that is removed on drop. The lock keeps one test from removing it under another.
struct ShimLib {
    path: PathBuf,
    created: bool,
    _lock: MutexGuard<'static, ()>,
}

impl ShimLib {
    fn get() -> Self {
        let lock = LIB_IN_USE.lock().unwrap_or_else(|e| e.into_inner());
        let path = Path::new(BIN).with_file_name("libbdemu.so");
        let created = !path.exists();
        if created {
            std::fs::write(&path, b"").unwrap();
        }
        ShimLib {
            path,
            created,
            _lock: lock,
        }
    }
}

impl Drop for ShimLib {
    fn drop(&mut self) {
        if self.created {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

// The child gets the args after `--` and the emulator's environment, and its exit code is
// passed through.
#[test]
fn run_passes_the_child_env_args_and_exit_code_through() {
    let lib = ShimLib::get();
    let cwd = scratch("run_child");
    std::fs::create_dir_all(cwd.join("p/discs/d")).unwrap();
    write_profile(&cwd.join("p"), 96);
    let script = r#"test "$BDEMU_PROFILE" = p || exit 11
        test "$BDEMU_DISC" = d || exit 12
        test "$LD_PRELOAD" = "$1" || exit 13
        test "$#" = 2 && test "$2" = "two words" || exit 14
        exit 7"#;
    let o = bdemu_in(
        &[
            "run",
            "--profile",
            "p",
            "--disc",
            "d",
            "--",
            "sh",
            "-c",
            script,
            "sh",
            lib.path.to_str().unwrap(),
            "two words",
        ],
        None,
        &cwd,
    );
    assert_eq!(o.status.code(), Some(7), "{}", stderr(&o));
    let _ = std::fs::remove_dir_all(&cwd);
}

// A command whose profile or disc cannot be emulated would talk to the real drive instead.
#[test]
fn run_does_not_start_the_command_without_a_usable_profile_and_disc() {
    let _lib = ShimLib::get();
    let cwd = scratch("run_unusable");
    for dir in ["good/discs/d", "no_toml"] {
        std::fs::create_dir_all(cwd.join(dir)).unwrap();
    }
    write_profile(&cwd.join("good"), 96);
    let json = r#"{"drive": {}, "inquiry": {"raw": ""}, "get_config": {}}"#;
    std::fs::write(cwd.join("drive.json"), json).unwrap();

    // (profile, --disc, inherited BDEMU_DISC, whether the command starts)
    for (profile, disc, inherited, starts) in [
        ("good", None, None, true),
        ("good", Some("d"), None, true),
        ("good", None, Some("d"), true),
        ("good", None, Some(""), true),
        ("drive.json", None, None, true),
        ("typo", None, None, false),
        ("no_toml", None, None, false),
        ("good", Some("typo"), None, false),
        ("good", Some(".."), None, false),
        ("good", None, Some("typo"), false),
        ("drive.json", Some("d"), None, false),
    ] {
        let case = format!("{profile} {disc:?} {inherited:?}");
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&cwd).env_remove("BDEMU_DISC");
        cmd.args(["run", "--profile", profile]);
        if let Some(d) = disc {
            cmd.args(["--disc", d]);
        }
        if let Some(d) = inherited {
            cmd.env("BDEMU_DISC", d);
        }
        cmd.args(["--", "sh", "-c", "echo started"]);
        let o = cmd.output().expect("spawn bdemu");
        assert_eq!(stdout(&o).contains("started"), starts, "{case}");
        assert_eq!(o.status.code(), Some(i32::from(!starts)), "{case}");
        if !starts {
            let err = stderr(&o);
            assert!(err.contains("was not started"), "{case}: {err}");
        }
    }
    let _ = std::fs::remove_dir_all(&cwd);
}

// --- documented examples ---

/// Whether a shipped disc holds sector 256, where every disc scan starts (the UDF anchor).
fn can_be_scanned(disc: &Path) -> bool {
    let sectors = std::fs::read(disc.join("sectors.bin")).unwrap_or_default();
    sectors.starts_with(b"BDSM") || sectors.len() > 256 * 2048
}

/// Check every `bdemu run` / `bdemu validate` example in `text`: the profile ships in the repo,
/// the disc can be scanned or an earlier example captured one into that profile, and
/// `freemkv info` has a URL. Returns how many there were.
fn check_examples(source: &str, text: &str) -> usize {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found = 0;
    let mut captured_into = Vec::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(profile) = words.iter().find(|w| w.starts_with("profiles/")) else {
            continue;
        };
        if line.contains("bdemu capture-disc ") {
            captured_into.extend(profile.split_once("/discs/").map(|(dir, _)| dir));
        }
        if !(line.contains("bdemu run ") || line.contains("bdemu validate ")) {
            continue;
        }
        found += 1;
        let dir = root.join(profile);
        assert!(dir.join("drive.toml").is_file(), "{source}: {line}");
        if let Some(i) = words.iter().position(|w| *w == "-d" || *w == "--disc") {
            let disc = dir.join("discs").join(words[i + 1]);
            assert!(
                can_be_scanned(&disc) || (!disc.exists() && captured_into.contains(profile)),
                "{source}: no disc to scan: {line}"
            );
        }
        if words
            .windows(2)
            .any(|w| w[0].ends_with("freemkv") && w[1] == "info")
        {
            assert!(line.contains("disc://"), "{source}: no URL: {line}");
        }
    }
    found
}

#[test]
fn documented_examples_use_what_ships() {
    let help = bdemu(&["--help"]);
    assert_eq!(check_examples("--help", &stdout(&help)), 2);
    let hint = bdemu(&["run", "--profile", "p"]);
    assert_eq!(check_examples("run hint", &stderr(&hint)), 1);
    let shipped = "profiles/hl-dt-st-bd-re-bu40n-1.03-nm00000";
    let valid = bdemu(&["validate", shipped]);
    assert_eq!(valid.status.code(), Some(0), "{}", stdout(&valid));
    let readme = include_str!("../README.md");
    assert!(check_examples("README.md", readme) >= 3);
}

// --- capture-disc ---

#[test]
fn capture_disc_needs_a_device_and_an_output_dir() {
    let o = bdemu(&["capture-disc", "/dev/null"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("Usage: bdemu capture-disc"));
}

#[test]
fn capture_disc_accepts_eject_anywhere_and_reports_open_failure() {
    let dir = scratch("capture_open_fail");
    let out = dir.join("out");
    let o = bdemu(&[
        "capture-disc",
        "--eject",
        "/nonexistent/bdemu-no-such-device",
        out.to_str().unwrap(),
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("Error: open drive"), "{}", stderr(&o));
    let _ = std::fs::remove_dir_all(&dir);
}

// --- control verbs ---

/// Accept one control connection on `dir/bdemu.sock`, send `reply`, and
/// return the command line received ("" if no client came within 10s).
fn serve_once(dir: &Path, reply: &'static str) -> std::thread::JoinHandle<String> {
    let listener = UnixListener::bind(dir.join("bdemu.sock")).expect("bind fake emulator");
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(_) => return String::new(),
            }
        };
        stream.set_nonblocking(false).unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        (&stream).write_all(reply.as_bytes()).unwrap();
        line.trim_end().to_string()
    })
}

fn control(tag: &str, args: &[&str], reply: &'static str) -> (Output, String) {
    let dir = scratch(tag);
    let server = serve_once(&dir, reply);
    let o = bdemu_in(args, Some(&dir), &dir);
    let got = server.join().expect("fake emulator thread");
    let _ = std::fs::remove_dir_all(&dir);
    (o, got)
}

#[test]
fn control_verbs_send_their_command_and_print_the_reply() {
    for (args, wire) in [
        (&["status"][..], "status"),
        (&["eject"][..], "eject"),
        (&["list-discs"][..], "list-discs"),
        (&["load", "disc_a"][..], "load disc_a"),
    ] {
        let (o, got) = control(
            &format!("ctl_{wire}").replace(' ', "_"),
            args,
            "OK\nline two\n.\n",
        );
        assert_eq!(got, wire, "{args:?}");
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", stderr(&o));
        assert_eq!(stdout(&o), "OK\nline two\n", "{args:?}");
    }
}

#[test]
fn control_error_reply_exits_nonzero() {
    let (o, _) = control("ctl_err", &["status"], "ERR nope\n.\n");
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("ERR nope"));
}

#[test]
fn control_reply_without_terminator_is_truncated() {
    let (o, _) = control("ctl_trunc", &["status"], "OK\n");
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("truncated"), "{}", stderr(&o));
}

#[test]
fn control_without_an_emulator_fails() {
    let dir = scratch("ctl_none");
    let o = bdemu_in(&["status"], Some(&dir), &dir);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("Cannot connect to bdemu"));
    let o = bdemu(&["status"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("XDG_RUNTIME_DIR"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn load_validates_its_disc_name() {
    let o = bdemu(&["load"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("Usage: bdemu load"));
    let o = bdemu(&["load", "a\nb"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("illegal control character"));
}
