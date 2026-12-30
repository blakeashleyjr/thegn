#[expect(clippy::disallowed_macros, reason = "Cargo build script directives")]
fn main() {
    // Only the release packaging and `just live` build paths set this identity.
    // An optimized build by itself is not evidence that it may open an
    // installed instance's state.
    let stamped = std::env::var("THEGN_RELEASE_BUILD").as_deref() == Ok("1");
    println!(
        "cargo:rustc-env=THEGN_RELEASE_STAMPED={}",
        u8::from(stamped)
    );
    println!("cargo:rerun-if-env-changed=THEGN_RELEASE_BUILD");
}
