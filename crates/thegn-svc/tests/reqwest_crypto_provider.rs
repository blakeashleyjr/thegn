#[test]
fn first_client_installs_and_retains_ring_provider() {
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());

    let client = thegn_svc::reqwest_client_builder()
        .build()
        .expect("the first configured reqwest client should build");
    let installed = std::sync::Arc::clone(
        rustls::crypto::CryptoProvider::get_default()
            .expect("the first install must set a crypto provider"),
    );

    assert!(client.get("https://example.com").build().is_ok());

    let _repeated_client = thegn_svc::reqwest_client_builder()
        .build()
        .expect("repeated client construction should remain valid");

    let after_repeat = std::sync::Arc::clone(
        rustls::crypto::CryptoProvider::get_default().expect("the provider must remain installed"),
    );
    assert!(std::sync::Arc::ptr_eq(&installed, &after_repeat));
}
