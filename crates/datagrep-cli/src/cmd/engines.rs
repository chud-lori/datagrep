use datagrep_drv_sidecar::{install as download, installable, is_installed, manifest, ENGINES};

use crate::exit::CliError;

pub fn list() -> Result<(), CliError> {
    for m in ENGINES {
        let state = if is_installed(m) {
            "installed"
        } else if installable(m) {
            "available"
        } else {
            "missing"
        };
        println!("{}\t{}", m.id, state);
    }
    Ok(())
}

pub async fn install(id: &str) -> Result<(), CliError> {
    let m = manifest(id).ok_or_else(|| {
        let ids: Vec<&str> = ENGINES.iter().map(|m| m.id).collect();
        CliError::usage(format!(
            "`{id}` is not an engine that can be installed (one of: {})",
            ids.join(", ")
        ))
    })?;
    if is_installed(m) {
        println!("the {} engine is already installed", m.display_name);
        return Ok(());
    }
    let path = download(m).await.map_err(CliError::query)?;
    println!(
        "installed the {} engine at {}",
        m.display_name,
        path.display()
    );
    Ok(())
}
