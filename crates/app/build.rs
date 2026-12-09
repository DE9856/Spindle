fn main() {
    // `fluent` on both OSes; it follows the system light/dark setting (user 2026-11-27).
    // Debug builds keep element debug info: the screen tests find controls by accessible
    // label (`i-slint-backend-testing` needs it). Release builds leave it out.
    let debug = std::env::var("PROFILE").is_ok_and(|p| p == "debug");
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into()).with_debug_info(debug);
    slint_build::compile_with_config("ui/app.slint", config).expect("compile ui/app.slint");
}
