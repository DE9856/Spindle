fn main() {
    // `fluent` on both OSes; it follows the system light/dark setting (user 2026-11-27).
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("compile ui/app.slint");
}
