fn main() {
    // The UI tests find a button by its label, and that needs the element names.
    // A release build leaves them out.
    let named = std::env::var("PROFILE").is_ok_and(|profile| profile == "debug");
    let config = slint_build::CompilerConfiguration::new().with_debug_info(named);
    slint_build::compile_with_config("ui/app.slint", config).unwrap();

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("packaging/icon/ryme.ico");
        res.compile().expect("embed the Ryme icon");
    }
}
