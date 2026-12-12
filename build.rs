fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && (std::env::var_os("CARGO_FEATURE_CUDA").is_some() || std::env::var_os("CARGO_FEATURE_QWEN_CUDA").is_some())
    {
        println!("cargo:rustc-link-lib=delayimp");
        println!("cargo:rustc-link-arg=/DELAYLOAD:cublas64_13.dll");
        if std::env::var_os("CARGO_FEATURE_QWEN_CUDA").is_some() {
            println!("cargo:rustc-link-arg=/DELAYLOAD:curand64_10.dll");
        }
    }
}
