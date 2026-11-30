fn main() {
    // Stile scuro per le barre di scorrimento dei widget standard.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("errore nell'interfaccia Slint");
}
