fn main() {
    // UI lives in .slint files under ui/, compiled at build time.
    // Linux: the fluent style (see README "GUI" for why).
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("compiling ui/app.slint");
}
