//! Secure entry is explicitly configured by the host, never inferred from IDE metadata.

#[test]
fn secure_entry_requires_https_and_redacts_its_debug_representation() {
    let entry =
        acp::SecureEntryUrl::parse("https://auth.example.test/sign-in?state=PRIVATE_CANARY")
            .expect("valid HTTPS entry");
    assert_eq!(
        entry.as_str(),
        "https://auth.example.test/sign-in?state=PRIVATE_CANARY"
    );
    assert!(!format!("{entry:?}").contains("PRIVATE_CANARY"));
    for invalid in [
        "",
        "http://auth.example.test/sign-in",
        "https://user:password@auth.example.test/sign-in",
        "https://[",
        "https://auth.example.test/white space",
        "https://auth.example.test/\nlog-injection",
    ] {
        let error = acp::SecureEntryUrl::parse(invalid).unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(!error.to_string().contains("password"));
    }
}
