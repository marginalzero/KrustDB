use std::process::Command;

#[test]
fn cli_reports_semver_version() {
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_krustdb")).args(args).output().unwrap();
    let expected = format!("krustdb {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(krustdb_engine::VERSION, env!("CARGO_PKG_VERSION"));
    let parts: Vec<_> = krustdb_engine::VERSION.split('.').collect();
    assert_eq!(parts.len(), 3, "version must be MAJOR.MINOR.PATCH: {}", krustdb_engine::VERSION);
    for part in parts {
        assert!(part.parse::<u64>().is_ok(), "non-numeric semver component: {part}");
    }
    for flag in ["--version", "-V"] {
        let out = run(&[flag]);
        assert!(out.status.success(), "{flag} failed: {:?}", out.stderr);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
    }
}

#[test]
fn cli_matches_the_build_and_keeps_q_and_k_available() {
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_krustdb")).args(args).output().unwrap();
    let help = run(&["--help"]);
    assert!(help.status.success());
    assert_eq!(String::from_utf8_lossy(&help.stdout).contains("--sql "), cfg!(feature = "sql"));
    let result = run(&["--sql", "SELECT 19 AS n"]);
    if cfg!(feature = "sql") {
        assert!(result.status.success());
        let json = String::from_utf8(result.stdout).unwrap();
        assert!(json.starts_with("{\"columns\":[") && json.trim_end().ends_with("\"rows\":[[19]]}"));
        assert!(!run(&["--sql", "DROP TABLE t"]).status.success());
    } else {
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
    }
    for expr in ["1+2", "k)1+2"] {
        let q = run(&["-e", expr]);
        assert!(q.status.success(), "{:?}", q.stderr);
        assert_eq!(String::from_utf8_lossy(&q.stdout).trim(), "3");
    }
}
