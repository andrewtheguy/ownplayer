fn main() {
    // Element debug info backs the element queries of the UI tests and of the
    // test driver; release binaries leave it out.
    let debug_info = std::env::var("PROFILE").as_deref() == Ok("debug")
        || std::env::var_os("CARGO_FEATURE_TEST_DRIVER").is_some();
    let config = slint_build::CompilerConfiguration::new().with_debug_info(debug_info);
    slint_build::compile_with_config("ui/app.slint", config).expect("compile ui/app.slint");
}
