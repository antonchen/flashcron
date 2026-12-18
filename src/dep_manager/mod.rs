//! Container dependency restoration and runtime synchronization.

use crate::db::DatabaseManager;
use crate::error::Result;
use crate::ipc::{PackageRestorePhase, PackageRestoreStatus};
use log::info;
use std::str::FromStr;
use tokio::sync::watch;

mod apt;
mod pip;
mod process;
mod validation;

static PACKAGE_MANAGER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PkgType {
    APT,
    PIP,
}

impl std::fmt::Display for PkgType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PkgType::APT => write!(f, "APT"),
            PkgType::PIP => write!(f, "PIP"),
        }
    }
}

impl FromStr for PkgType {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "APT" => Ok(PkgType::APT),
            "PIP" => Ok(PkgType::PIP),
            _ => Err(format!("Unknown package type: {s}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PkgStatus {
    Failed = 0,
    Installed = 1,
    Pending = 2,
}

impl From<i64> for PkgStatus {
    fn from(v: i64) -> Self {
        match v {
            0 => PkgStatus::Failed,
            1 => PkgStatus::Installed,
            _ => PkgStatus::Pending,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ManagedPackage {
    pub id: i64,
    pub pkg_type: PkgType,
    pub name: String,
    pub status: PkgStatus,
    pub target: Option<String>,
    pub current: Option<String>,
    pub error_msg: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PackageSources {
    pub apt_mirror: Option<String>,
    pub pip_index_url: String,
}

/// Read the repository addresses shown in the dashboard.
///
/// # Errors
/// Returns an error if the system sources or configured PIP index cannot be read.
pub async fn package_sources() -> std::io::Result<PackageSources> {
    let apt_mirror = tokio::task::spawn_blocking(apt::read_apt_mirror)
        .await
        .map_err(std::io::Error::other)??;
    let configured_index = pip::read_pip_index_url().await?;
    let pip_index_url = if configured_index.is_empty() {
        std::env::var("PIP_INDEX_URL")
            .ok()
            .filter(|index| !index.trim().is_empty())
            .unwrap_or_else(|| "https://pypi.org/simple".to_owned())
    } else {
        configured_index
    };
    Ok(PackageSources {
        apt_mirror,
        pip_index_url,
    })
}

/// Update the system APT mirror or virtual environment PIP index.
///
/// # Errors
/// Returns an error if the source is invalid, unsupported, or cannot be saved.
pub async fn set_package_source(kind: &str, value: &str) -> std::io::Result<()> {
    let _guard = PACKAGE_MANAGER_LOCK.lock().await;
    match kind {
        "apt" => {
            let value = validation::apt_mirror(value)?;
            tokio::task::spawn_blocking(move || apt::replace_apt_mirror(&value))
                .await
                .map_err(std::io::Error::other)??;
            Ok(())
        }
        "pip" => pip::set_pip_index_url(value).await,
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Unknown package source",
        )),
    }
}

pub use validation::{package_name as is_valid_pkg_name, package_version as is_valid_pkg_version};

/// Install pending and previously failed packages.
///
/// # Errors
/// Returns an error if the pending list cannot be read or a package batch fails.
pub async fn sync_packages(db: &DatabaseManager) -> Result<()> {
    let pending = db.get_pending_packages().await?;
    sync_package_list(pending, db, None).await
}

/// Restore the full persisted manifest in a newly created container.
///
/// # Errors
/// Returns an error if the manifest cannot be read or a package batch fails.
pub async fn restore_packages(
    db: &DatabaseManager,
    restore_tx: watch::Sender<PackageRestoreStatus>,
) -> Result<()> {
    restore_tx.send_replace(PackageRestoreStatus::restoring());
    let result = match db.list_packages().await {
        Ok(packages) => sync_package_list(packages, db, Some(restore_tx.clone())).await,
        Err(error) => Err(error),
    };
    match &result {
        Ok(()) => restore_tx.send_replace(PackageRestoreStatus::ready()),
        Err(error) => {
            let output = restore_tx.borrow().output.clone();
            restore_tx.send_replace(PackageRestoreStatus {
                phase: PackageRestorePhase::Failed,
                output,
                error: Some(error.to_string()),
            })
        }
    };
    result
}

async fn sync_package_list(
    pending: Vec<ManagedPackage>,
    db: &DatabaseManager,
    restore_tx: Option<watch::Sender<PackageRestoreStatus>>,
) -> Result<()> {
    let _guard = PACKAGE_MANAGER_LOCK.lock().await;
    if pending.is_empty() {
        return Ok(());
    }

    info!(status = "syncing packages", count = pending.len(); "");

    let mut apt_pkgs = Vec::new();
    let mut pip_pkgs = Vec::new();

    for pkg in pending {
        match pkg.pkg_type {
            PkgType::APT => apt_pkgs.push(pkg),
            PkgType::PIP => pip_pkgs.push(pkg),
        }
    }

    // Process concurrently
    let apt_restore = restore_tx.clone();
    let apt = async {
        if !apt_pkgs.is_empty() {
            apt::process_apt(apt_pkgs, db, apt_restore).await?;
        }
        Ok::<_, crate::error::Error>(())
    };

    let pip = async {
        if !pip_pkgs.is_empty() {
            pip::process_pip(pip_pkgs, db, restore_tx).await?;
        }
        Ok::<_, crate::error::Error>(())
    };

    let (apt_result, pip_result) = tokio::join!(apt, pip);
    apt_result?;
    pip_result?;

    info!(status = "package sync completed"; "");
    Ok(())
}

async fn record_installation(
    db: &DatabaseManager,
    packages: Vec<ManagedPackage>,
    kind: PkgType,
    result: std::io::Result<std::process::Output>,
) -> Result<()> {
    let message = match result {
        Ok(output) if output.status.success() => {
            for pkg in packages {
                let version = match kind {
                    PkgType::APT => apt::installed_version(&pkg.name).await,
                    PkgType::PIP => pip::installed_version(&pkg.name).await,
                };
                let _ = db
                    .update_package_status(pkg.id, PkgStatus::Installed, None, version)
                    .await;
            }
            return Ok(());
        }
        Ok(output) => String::from_utf8_lossy(&output.stderr).into_owned(),
        Err(error) => error.to_string(),
    };
    log::error!(pkg = &*kind.to_string(),status="failed",error=&*message; "");
    for pkg in packages {
        let _ = db
            .update_package_status(pkg.id, PkgStatus::Failed, Some(message.clone()), None)
            .await;
    }
    Err(crate::error::Error::config(message))
}

async fn valid_packages(
    packages: Vec<ManagedPackage>,
    db: &DatabaseManager,
) -> Vec<ManagedPackage> {
    let mut names_to_install = Vec::new();
    for pkg in packages {
        if is_valid_pkg_name(&pkg.name) {
            names_to_install.push(pkg);
        } else {
            let _ = db
                .update_package_status(
                    pkg.id,
                    PkgStatus::Failed,
                    Some("Invalid package name".to_string()),
                    None,
                )
                .await;
        }
    }

    names_to_install
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_pkg_name() {
        assert!(is_valid_pkg_name("python3-pip"));
        assert!(is_valid_pkg_name("libssl-dev"));
        assert!(is_valid_pkg_name("g++"));
        assert!(is_valid_pkg_name("numpy-1.21.0"));
        assert!(is_valid_pkg_name("a_b.c+d"));
        assert!(!is_valid_pkg_name("rm -rf /"));
        assert!(!is_valid_pkg_name("foo&bar"));
        assert!(!is_valid_pkg_name("foo bar"));
        assert!(!is_valid_pkg_name(""));
    }

    #[test]
    fn test_valid_pkg_version() {
        assert!(is_valid_pkg_version("1.2.3"));
        assert!(is_valid_pkg_version(">=1.0.0"));
        assert!(is_valid_pkg_version("~=2.0"));
        assert!(is_valid_pkg_version("==1.2.3"));
        assert!(is_valid_pkg_version("1.2.3-alpha.1"));
        assert!(!is_valid_pkg_version("rm -rf /"));
        assert!(!is_valid_pkg_version("foo&bar"));
        assert!(!is_valid_pkg_version("foo bar"));
        assert!(!is_valid_pkg_version(""));
    }
}
