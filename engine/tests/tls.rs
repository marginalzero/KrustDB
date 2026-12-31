use std::process::Command;

#[test]
fn native_tls_clients_validate_hostnames_and_client_identities() {
    let probe = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tls_client.py");
    let result = Command::new("python3")
        .arg(probe)
        .arg(env!("CARGO_BIN_EXE_krustdb"))
        .output()
        .expect("run the TLS integration fixture with Python 3 and openssl");
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
}
