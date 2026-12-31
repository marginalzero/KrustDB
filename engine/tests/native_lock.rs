use krustdb_engine::fs::{FileSystem, OpenMode, RealFs, try_acquire_path_lock};
use std::{env, io, path::PathBuf, process::Command};

#[test]
fn competing_process_respects_writer_identity_and_release() {
    const LOCK: &str = "KRUSTDB_TEST_LOCK_PATH";
    const BUSY: &str = "KRUSTDB_TEST_LOCK_BUSY";
    let mut fs = RealFs::new();
    if let Some(path) = env::var_os(LOCK) {
        let result = try_acquire_path_lock(&mut fs, &PathBuf::from(path));
        if env::var_os(BUSY).is_some() {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        } else {
            fs.close(result.unwrap()).unwrap();
        }
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("writer.lock");
    let alias = dir.path().join("writer alias.lock");
    let held = try_acquire_path_lock(&mut fs, &path).unwrap();
    std::fs::hard_link(&path, &alias).unwrap();
    let observed = fs.open(&alias, OpenMode::Read).unwrap();
    assert_eq!(fs.fd_identity(held).unwrap(), fs.identity(&alias).unwrap());
    assert_eq!(fs.fd_identity(held).unwrap(), fs.fd_identity(observed).unwrap());
    fs.close(observed).unwrap();
    let child = |busy| {
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.args(["--exact", "competing_process_respects_writer_identity_and_release"]).env(LOCK, &alias);
        if busy { cmd.env(BUSY, "1"); } else { cmd.env_remove(BUSY); }
        assert!(cmd.status().unwrap().success());
    };
    child(true);
    fs.close(held).unwrap();
    child(false);
}

#[test]
fn identity_failures_release_the_descriptor_and_reach_the_caller() {
    use krustdb_engine::fs::{Fault, SimFs, acquire_path_lock};
    let mut fs = SimFs::default();
    let path = std::path::Path::new("/writer.lock");
    for acquire in [acquire_path_lock, try_acquire_path_lock] {
        for failure in [Fault::PathIdentity, Fault::DescriptorIdentity] {
            fs.fail_next(failure);
            assert!(acquire(&mut fs, path).unwrap_err().to_string().contains("identity"));
            let fd = try_acquire_path_lock(&mut fs, path).unwrap();
            fs.close(fd).unwrap();
        }
    }
}
