use super::{process, valid_packages, ManagedPackage, PkgStatus};
use crate::{db::DatabaseManager, error::Result, ipc::PackageRestoreStatus};
use log::{info, warn};
use tokio::{process::Command, sync::watch};
pub(super) async fn read_pip_index_url() -> std::io::Result<String> {
    let output = Command::new("pip")
        .args(["config", "get", "global.index-url"])
        .output()
        .await?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else if output.status.code() == Some(1)
        && String::from_utf8_lossy(&output.stderr).trim() == "ERROR: No such key - global.index-url"
    {
        Ok(String::new())
    } else {
        Err(std::io::Error::other(format!(
            "pip config get global.index-url failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

pub(super) async fn set_pip_index_url(index: &str) -> std::io::Result<()> {
    super::validation::pip_index(index)?;
    let output = Command::new("pip")
        .args(["config", "--site", "set", "global.index-url", index])
        .output()
        .await?;
    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

pub(super) async fn process_pip(
    packages: Vec<ManagedPackage>,
    db: &DatabaseManager,
    restore_tx: Option<watch::Sender<PackageRestoreStatus>>,
) -> Result<()> {
    // Environment check
    let has_venv = std::env::var("VIRTUAL_ENV").is_ok() || std::env::var("CONDA_PREFIX").is_ok();

    if !has_venv {
        let err_msg = "PIP installation requires a virtual environment (venv/conda) to prevent system contamination.";
        warn!(pkg = "PIP", error = err_msg; "");
        for pkg in packages {
            let _ = db
                .update_package_status(pkg.id, PkgStatus::Failed, Some(err_msg.to_string()), None)
                .await;
        }
        return Err(crate::error::Error::config(err_msg));
    }

    let names_to_install = valid_packages(packages, db).await;
    if names_to_install.is_empty() {
        return Ok(());
    }

    let pkg_names: Vec<String> = names_to_install
        .iter()
        .map(|p| {
            if let Some(ref ver) = p.target {
                if ver.starts_with('=')
                    || ver.starts_with('>')
                    || ver.starts_with('<')
                    || ver.starts_with('~')
                    || ver.starts_with('^')
                {
                    format!("{}{}", p.name, ver)
                } else {
                    format!("{}=={}", p.name, ver)
                }
            } else {
                p.name.clone()
            }
        })
        .collect();
    info!(pkg = "PIP", status = "installing", count = pkg_names.len(); "");

    let mut cmd = Command::new("pip");
    cmd.arg("install")
        .arg("--no-cache-dir")
        .arg("--upgrade")
        .args(&pkg_names);

    match read_pip_index_url().await {
        Ok(index) if !index.is_empty() => {
            cmd.arg("--index-url").arg(index);
        }
        Ok(_) => {}
        Err(error) => {
            let message = error.to_string();
            for pkg in names_to_install {
                db.update_package_status(pkg.id, PkgStatus::Failed, Some(message.clone()), None)
                    .await?;
            }
            return Err(crate::error::Error::config(message));
        }
    }

    let result = process::run(cmd, restore_tx).await;
    super::record_installation(db, names_to_install, super::PkgType::PIP, result).await
}

pub(super) async fn installed_version(name: &str) -> Option<String> {
    let output = Command::new("pip")
        .args(["show", name])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("Version: "))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}
