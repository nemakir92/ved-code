fn main() {
    // Lets `venus update` download the release asset for the platform this binary was built for.
    println!(
        "cargo:rustc-env=VENUS_BUILD_TARGET={}",
        std::env::var("TARGET").unwrap_or_default()
    );
    println!("cargo:rerun-if-changed=build.rs");
}
