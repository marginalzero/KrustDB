use krustdb_engine::fs::{FileSystem, RealFs, publish_in_dir, read_in_dir};

#[test]
fn replacing_a_path_does_not_redirect_pinned_publication() {
    let root = tempfile::tempdir().unwrap();
    let live = root.path().join("live");
    let moved = root.path().join("moved");
    std::fs::create_dir(&live).unwrap();
    let mut fs = RealFs::new();
    let dir = fs.open_dir(&live).unwrap();
    publish_in_dir(&mut fs, dir, "v", b"before").unwrap();
    let original = fs.dir_identity(dir).unwrap();
    std::fs::rename(&live, &moved).unwrap();
    std::fs::create_dir(&live).unwrap();
    std::fs::write(live.join("v"), b"new generation").unwrap();
    assert_eq!(fs.identity(&moved).unwrap(), original);
    assert_ne!(fs.identity(&live).unwrap(), original);
    assert_eq!(read_in_dir(&mut fs, dir, "v").unwrap(), b"before");
    publish_in_dir(&mut fs, dir, "v", b"after").unwrap();
    assert_eq!(std::fs::read(moved.join("v")).unwrap(), b"after");
    assert_eq!(fs.identity_in_dir(dir, "v").unwrap(), fs.identity(&moved.join("v")).unwrap());
    assert_eq!(fs.stat_in_dir(dir, "v").unwrap().len, 5);
    fs.remove_in_dir(dir, "v").unwrap();
    fs.sync_open_dir(dir).unwrap();
    fs.close_dir(dir).unwrap();
    assert_eq!(std::fs::read(live.join("v")).unwrap(), b"new generation");
    assert!(!moved.join("v").exists());
}

#[cfg(unix)]
#[test]
fn relative_metadata_and_identity_follow_the_same_entry() {
    use std::{ffi::OsStr, io::ErrorKind, os::unix::{ffi::OsStrExt, fs::symlink}};

    let root = tempfile::tempdir().unwrap();
    let name = OsStr::new("column μ");
    let file = root.path().join(name);
    let link = root.path().join("link");
    let mut fs = RealFs::new();
    let dir = fs.open_dir(root.path()).unwrap();
    for invalid in [OsStr::new("other/file"), OsStr::from_bytes(b"x\0y")] {
        assert_eq!(fs.stat_in_dir_os(dir, invalid).unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(fs.identity_in_dir_os(dir, invalid).unwrap_err().kind(), ErrorKind::InvalidInput);
    }

    std::fs::write(&file, b"data").unwrap();
    symlink(name, &link).unwrap();
    for entry in [name, OsStr::new("link")] {
        assert_eq!(fs.stat_in_dir_os(dir, entry).unwrap(), fs.stat(&file).unwrap());
        assert_eq!(fs.identity_in_dir_os(dir, entry).unwrap(), fs.identity(&file).unwrap());
    }
    std::fs::remove_file(file).unwrap();
    assert_eq!(fs.stat_in_dir(dir, "link").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(fs.identity_in_dir(dir, "link").unwrap_err().kind(), ErrorKind::NotFound);
    fs.close_dir(dir).unwrap();
}
