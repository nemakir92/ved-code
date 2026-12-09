fn main() {
    // Lets `ved update` download the release asset for the platform this binary was built for.
    println!(
        "cargo:rustc-env=VED_BUILD_TARGET={}",
        std::env::var("TARGET").unwrap_or_default()
    );
    println!("cargo:rerun-if-changed=build.rs");
}
