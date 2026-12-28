fn main() {
  // What the tests find an element by its name with, as a screen reader does.
  // A release carries no names, and its tests leave those out.
  let debug = std::env::var("PROFILE").is_ok_and(|profile| profile == "debug");
  slint_build::compile_with_config(
    "ui/app.slint",
    slint_build::CompilerConfiguration::new()
      .with_style("fluent".into())
      .with_debug_info(debug),
  )
  .expect("ui/app.slint compiles");
}
