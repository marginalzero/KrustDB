//! Build the C client in `tests/client.c` against the produced library and
//! run it against an engine served from this process.
use krustdb_engine::{Database, ipc};
use std::{env, net::TcpListener, path::PathBuf, process::Command, thread};

fn library_dir(name: &str) -> PathBuf {
    if let Some(artifact) = env::var_os("KRUSTDB_TEST_CDYLIB").map(PathBuf::from) {
        assert!(artifact.is_absolute() && artifact.is_file());
        assert_eq!(artifact.file_name().unwrap(), name);
        return artifact.parent().unwrap().to_path_buf();
    }
    /*
     * Cargo can put the test under either deps/ or build/<crate>/<hash>/out/.
     * Restrict lookup to this target and profile, including Cargo's library
     * search paths for builds where the cdylib has its own output directory.
     */
    let exe = env::current_exe().unwrap();
    let profile = exe.ancestors()
        .find(|dir| dir.ends_with("deps") || dir.ends_with("build"))
        .and_then(|dir| dir.parent())
        .expect("Cargo test output directory");
    let variable = if cfg!(target_os = "macos") { "DYLD_FALLBACK_LIBRARY_PATH" } else { "LD_LIBRARY_PATH" };
    let paths = env::var_os(variable).unwrap_or_default();
    let search = env::split_paths(&paths).filter(|dir| dir.starts_with(profile) && dir != profile);
    std::iter::once(profile.join("deps"))
        .chain(search)
        .chain(std::iter::once(profile.to_owned()))
        .find(|dir| dir.join(name).is_file())
        .unwrap_or_else(|| panic!("{name} was not built under {}", profile.display()))
}

#[test]
fn a_separately_compiled_c_client_uses_the_library() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || ipc::serve(listener, Database::new()));

    let name = if cfg!(target_os = "macos") { "libkrustdb.dylib" } else { "libkrustdb.so" };
    let lib = library_dir(name);
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path();
    let exe = out.join("client");
    let built = Command::new(env::var("CC").unwrap_or_else(|_| "cc".into()))
        .args(["-std=c11", "-Wall", "-Werror", "-I"]).arg(manifest.join("include"))
        .arg(manifest.join("tests/client.c"))
        .arg("-L").arg(&lib).arg("-lkrustdb")
        .arg(format!("-Wl,-rpath,{}", lib.display()))
        .arg("-o").arg(&exe)
        .output().unwrap();
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    let run = Command::new(&exe).arg(port.to_string()).output().unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert_eq!(run.stdout, b"ok\n");

    /*
     * Again under AddressSanitizer, when the compiler has it, so an object
     * written past its allocation fails even if the values look right.
     */
    let checked = out.join("client-asan");
    let built = Command::new(env::var("CC").unwrap_or_else(|_| "cc".into()))
        .args(["-std=c11", "-g", "-fsanitize=address", "-I"]).arg(manifest.join("include"))
        .arg(manifest.join("tests/client.c"))
        .arg("-L").arg(&lib).arg("-lkrustdb")
        .arg(format!("-Wl,-rpath,{}", lib.display()))
        .arg("-o").arg(&checked)
        .output().unwrap();
    if built.status.success() {
        let run = Command::new(&checked).arg(port.to_string()).env("ASAN_OPTIONS", "detect_leaks=0").output().unwrap();
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(run.stdout, b"ok\n");
    }

    // Check C linkage without requiring a C++ compiler on C-only installations.
    let cxx = env::var_os("CXX");
    let linkage = out.join("linkage");
    let built = Command::new(cxx.as_deref().unwrap_or(std::ffi::OsStr::new("c++")))
        .args(["-std=c++11", "-Wall", "-Werror", "-I"]).arg(manifest.join("include"))
        .arg(manifest.join("tests/linkage.cpp"))
        .arg("-L").arg(&lib).arg("-lkrustdb")
        .arg(format!("-Wl,-rpath,{}", lib.display()))
        .arg("-o").arg(&linkage)
        .output();
    match built {
        Err(e) if cxx.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping C++ linkage check: no c++ compiler");
        }
        Err(e) => panic!("could not run the C++ compiler: {e}"),
        Ok(built) => {
            assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
            let run = Command::new(linkage).output().unwrap();
            assert!(run.status.success(), "{run:?}");
        }
    }
}

#[test]
#[cfg(unix)]
fn registered_native_extension_returns_owned_values_and_propagates_errors() {
    let name = if cfg!(target_os = "macos") { "libkrustdb.dylib" } else { "libkrustdb.so" };
    let lib = library_dir(name);
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("registered.so");
    let build = Command::new(env::var("CC").unwrap_or_else(|_| "cc".into()))
        .args(["-shared", "-fPIC", "-I"]).arg(source.join("include"))
        .arg(source.join("tests/extension.c")).arg("-L").arg(&lib)
        .arg("-lkrustdb").arg(format!("-Wl,-rpath,{}",lib.display()))
        .arg("-o").arg(&plugin).output().unwrap();
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    let mut db = Database::new();
    let mut s = db.console_session();
    unsafe { db.register_extension(&lib.join(name), &plugin, "choose_second", 2).unwrap(); }
    let path = [b":", plugin.as_os_str().as_encoded_bytes()].concat();
    let path = krustdb_engine::Value::Vector(krustdb_engine::Column::Chars(path.into()));
    let setup = format!("f:`${path};g:f 2:(`choose_second;2)");
    db.evaluate(&mut s, &setup).unwrap();
    assert_eq!(db.evaluate(&mut s, "g[1;42]").unwrap().to_string(), "42");
    assert_eq!(db.evaluate(&mut s, "g[1;`s]").unwrap_err().text(), "type");
    assert_eq!(db.evaluate(&mut s, "p:g[1;];p 17").unwrap().to_string(), "17");
    assert!(db.evaluate(&mut s, "f 2:(`absent;1)").is_err());
    assert!(db.evaluate(&mut s, "-8!g").is_err());
    unsafe { db.register_extension(&lib.join(name), &plugin, "descriptor_fixture", 1).unwrap(); }
    db.evaluate(&mut s,"fdtest:f 2:(`descriptor_fixture;1); fdtest 1i").unwrap();
    assert!(db.poll_extension_descriptors());
    assert_eq!(db.evaluate(&mut s, "fdtest 0i").unwrap(), krustdb_engine::Value::Int(42));
    assert!(!db.poll_extension_descriptors());
    unsafe { db.register_extension(&lib.join(name), &plugin, "register_fixture_vfs", 1).unwrap(); }
    assert_eq!(db.evaluate(&mut s, "reg:f 2:(`register_fixture_vfs;1);reg 0;read1 `:fixture://root/x").unwrap().to_string(), "0x002a80ff");
    assert_eq!(db.evaluate(&mut s, "hcount `:fixture://root/x").unwrap().to_string(), "4");
    assert_eq!(db.evaluate(&mut s, "(key `:fixture://root)~enlist `x").unwrap(), krustdb_engine::Value::Bool(true));


}
