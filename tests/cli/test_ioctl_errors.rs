use crate::helpers::YoloSession;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::close;
use std::fs;
use std::fs::OpenOptions;

/// Snapshot must fail with EBUSY while a staged file is held open.
#[test]
fn snapshot_rejects_while_staging_fd_open() {
    let s = YoloSession::new().expect("session setup");

    // Write creates a staged file (inode store copy).
    fs::write(s.mnt_path("hello.txt"), "modified\n").expect("write");

    // Hold a write fd open — this increments staging_fd_count.
    let _fd = OpenOptions::new()
        .write(true)
        .open(s.mnt_path("hello.txt"))
        .expect("open staged file for write");

    let (ok, _, stderr) = s.cli_output(&["snapshot", "should-fail"]).unwrap();
    assert!(!ok, "snapshot should fail while staging fd is open");
    assert!(
        stderr.contains("Device or resource busy"),
        "should report EBUSY: {stderr}"
    );

    // After closing the fd, snapshot should succeed.
    drop(_fd);
    s.cli(&["snapshot", "after-close"])
        .expect("snapshot should succeed after fd close");
}

/// Abort must fail with EBUSY while a staged file is held open.
#[test]
fn abort_rejects_while_staging_fd_open() {
    let s = YoloSession::new().expect("session setup");

    fs::write(s.mnt_path("hello.txt"), "modified\n").expect("write");

    let _fd = OpenOptions::new()
        .write(true)
        .open(s.mnt_path("hello.txt"))
        .expect("open staged file for write");

    let (ok, _, stderr) = s.cli_output(&["abort", "--force"]).unwrap();
    assert!(!ok, "abort should fail while staging fd is open");
    assert!(
        stderr.contains("Device or resource busy"),
        "should report EBUSY: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(s.mnt_path("hello.txt")).unwrap(),
        "modified\n",
        "rejected abort must preserve the staged view"
    );
    assert!(
        fs::read_to_string(s.root.join(".yolofs/journal"))
            .unwrap()
            .contains("S\0/"),
        "rejected abort must preserve the artifact"
    );

    drop(_fd);
    s.cli(&["abort", "--force"])
        .expect("abort should succeed after fd close");
}

/// Travel must fail with EBUSY while a staged file is held open.
#[test]
fn travel_rejects_while_staging_fd_open() {
    let s = YoloSession::new().expect("session setup");

    fs::write(s.mnt_path("hello.txt"), "v1\n").expect("write v1");
    s.cli(&["snapshot", "v1"]).expect("snapshot v1");

    // Modify again and hold the fd open.
    fs::write(s.mnt_path("hello.txt"), "v2\n").expect("write v2");
    let _fd = OpenOptions::new()
        .write(true)
        .open(s.mnt_path("hello.txt"))
        .expect("open staged file for write");

    let (ok, _, stderr) = s.cli_output(&["travel", "1"]).unwrap();
    assert!(!ok, "travel should fail while staging fd is open");
    assert!(
        stderr.contains("Device or resource busy"),
        "should report EBUSY: {stderr}"
    );
    drop(_fd);
    s.cli(&["travel", "1"])
        .expect("travel should succeed after fd close");
}

/// Commit must fail with EBUSY while a staged file is held open.
#[test]
fn commit_rejects_while_staging_fd_open() {
    let s = YoloSession::new().expect("session setup");

    fs::write(s.mnt_path("hello.txt"), "modified\n").expect("write");

    let _fd = OpenOptions::new()
        .write(true)
        .open(s.mnt_path("hello.txt"))
        .expect("open staged file for write");

    let (ok, _, stderr) = s.cli_output(&["commit"]).unwrap();
    assert!(!ok, "commit should fail while staging fd is open");
    assert!(
        stderr.contains("Device or resource busy"),
        "should report EBUSY: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(s.base_path("hello.txt")).unwrap(),
        "base content\n",
        "rejected commit must not change base"
    );
    assert!(
        fs::read_to_string(s.root.join(".yolofs/journal"))
            .unwrap()
            .contains("S\0/"),
        "rejected commit must preserve the artifact"
    );

    drop(_fd);
    s.cli(&["commit"])
        .expect("commit should succeed after fd close");
}

/// An access-mode-3 (O_ACCMODE) open is counted as a staging fd (it passes
/// the read+write permission check), but the kernel gives it neither
/// FMODE_READ nor FMODE_WRITE. While open it must block snapshot; once
/// closed it must release the count, or every later snapshot fails with EBUSY.
#[test]
fn snapshot_rejects_while_accmode_fd_open() {
    let s = YoloSession::new().expect("session setup");

    fs::write(s.mnt_path("hello.txt"), "modified\n").expect("write");

    let fd = open(&s.mnt_path("hello.txt"), OFlag::O_ACCMODE, Mode::empty())
        .expect("open staged file with access mode 3");

    let (ok, _, stderr) = s.cli_output(&["snapshot", "should-fail"]).unwrap();
    assert!(!ok, "snapshot should fail while access-mode-3 fd is open");
    assert!(
        stderr.contains("Device or resource busy"),
        "should report EBUSY: {stderr}"
    );

    close(fd).expect("close");
    s.cli(&["snapshot", "after-close"])
        .expect("snapshot should succeed after access-mode-3 fd close");
}

/// Same as above for a file not yet staged: the mode-3 open takes the COW
/// path, and closing it must still release the count. Base stays untouched.
#[test]
fn snapshot_succeeds_after_accmode_fd_closed_on_base_file() {
    let s = YoloSession::new().expect("session setup");

    let fd = open(&s.mnt_path("hello.txt"), OFlag::O_ACCMODE, Mode::empty())
        .expect("open base file with access mode 3");
    close(fd).expect("close");

    s.cli(&["snapshot", "after-close"])
        .expect("snapshot should succeed after access-mode-3 fd close");
    assert_eq!(
        fs::read_to_string(s.base_path("hello.txt")).unwrap(),
        "base content\n",
        "access-mode-3 open must not change base"
    );
}
