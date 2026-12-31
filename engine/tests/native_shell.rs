use krustdb_engine::{FilePolicy, Host, SystemHost};
use std::collections::BTreeMap;

#[test]
fn native_shell_preserves_quotes_environment_and_exit_status() {
    let mut host = SystemHost::new(FilePolicy::LocalOnly);
    let env = BTreeMap::from([("KRUSTDB_SHELL_TEXT".into(), "two words".into())]);
    #[cfg(windows)]
    let (command, fail) = ("echo \"%KRUSTDB_SHELL_TEXT%\"", "exit /b 17");
    #[cfg(not(windows))]
    let (command, fail) = ("printf '\"%s\"\\n' \"$KRUSTDB_SHELL_TEXT\"", "exit 17");
    let bytes = host.shell_with_environment(command, &env).unwrap();
    assert_eq!(String::from_utf8(bytes).unwrap().trim_end(), "\"two words\"");
    assert!(host.shell(fail).is_err());
}
