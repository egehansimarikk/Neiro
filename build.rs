use std::{collections::HashMap, env, error::Error, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR is not set")?);

    let config = slint_build::CompilerConfiguration::new()
        .with_style("material".into())
        .with_library_paths(HashMap::from([(
            "material".to_string(),
            manifest_dir.join("ui/vendor/material-1.1.0/material.slint"),
        )]))
        .with_bundled_translations(manifest_dir.join("translations"))
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);

    slint_build::compile_with_config("ui/main.slint", config)?;
    println!("cargo:rerun-if-changed=translations");
    #[cfg(windows)]
    embed_icon()?;
    Ok(())
}

/// Gives `neiro.exe` its icon and name in Explorer, the Start Menu and the media flyout. The icon
/// is `packaging/io.github.egehansimarikk.Neiro.svg` at 16 to 256 pixels: change both.
#[cfg(windows)]
fn embed_icon() -> std::io::Result<()> {
    const ICON: &str = "assets/neiro.ico";
    println!("cargo:rerun-if-changed={ICON}");
    winresource::WindowsResource::new()
        .set_icon(ICON)
        .set("ProductName", "Neiro")
        .set("FileDescription", "Neiro")
        .compile()
}
