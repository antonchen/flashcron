use super::{process, valid_packages, ManagedPackage, PkgStatus};
use crate::{db::DatabaseManager, error::Result, ipc::PackageRestoreStatus};
use log::{info, warn};
use std::{fs, io::Write, path::PathBuf};
use tokio::{process::Command, sync::watch};

fn apt_source_files() -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let main = PathBuf::from("/etc/apt/sources.list");
    if fs::symlink_metadata(&main).is_ok_and(|meta| meta.file_type().is_file()) {
        files.push(main);
    }

    let dir = PathBuf::from("/etc/apt/sources.list.d");
    match fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let supported = matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("list" | "sources")
                );
                if supported
                    && fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file())
                {
                    files.push(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    files.sort();
    Ok(files)
}

fn write_source_file(path: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    let metadata = fs::metadata(path)?;
    let temp = path.with_extension(format!("flashcron-{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = (|| {
        file.write_all(content)?;
        file.sync_all()?;
        fs::set_permissions(&temp, metadata.permissions())?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub(super) fn read_apt_mirror() -> std::io::Result<Option<String>> {
    if !is_debian_system()? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "APT mirror management supports Debian only",
        ));
    }
    read_apt_mirror_from_files(apt_source_files()?)
}

fn read_apt_mirror_from_files(files: Vec<PathBuf>) -> std::io::Result<Option<String>> {
    let pattern = regex::Regex::new(r"(https?://[A-Za-z0-9.-]+(?::[0-9]+)?)/debian/?(?:\s|$)")
        .expect("valid Debian mirror pattern");
    let mut mirrors = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path)?;
        for line in text.lines() {
            let active = line.split('#').next().unwrap_or("");
            mirrors.extend(
                pattern
                    .captures_iter(active)
                    .map(|found| found[1].to_owned()),
            );
        }
    }
    mirrors.sort();
    mirrors.dedup();
    if mirrors.len() > 1 {
        return Ok(None);
    }
    Ok(mirrors.pop())
}

pub(super) fn replace_apt_mirror(mirror: &str) -> std::io::Result<()> {
    if !is_debian_system()? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "APT mirror management supports Debian only",
        ));
    }
    let pattern = regex::Regex::new(
        r"https?://[A-Za-z0-9.-]+(?::[0-9]+)?(/debian(?:-security)?/?)([ \t\r\n]|$)",
    )
    .expect("valid Debian repository pattern");
    let mut updates = Vec::new();
    for path in apt_source_files()? {
        let text = fs::read_to_string(&path)?;
        let mut matched = false;
        let mut rewritten = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let (active, comment) = line.split_at(line.find('#').unwrap_or(line.len()));
            rewritten.push_str(&pattern.replace_all(active, |found: &regex::Captures<'_>| {
                matched = true;
                format!("{mirror}{}{}", &found[1], &found[2])
            }));
            rewritten.push_str(comment);
        }
        if matched {
            updates.push((path, rewritten));
        }
    }
    if updates.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No supported Debian repository URIs found",
        ));
    }
    for (path, content) in updates {
        write_source_file(&path, content.as_bytes())?;
    }
    Ok(())
}

fn is_debian_system() -> std::io::Result<bool> {
    let os_release = fs::read_to_string("/etc/os-release")?;
    Ok(os_release
        .lines()
        .any(|line| line.trim() == "ID=debian" || line.trim() == "ID=\"debian\""))
}

pub(super) async fn process_apt(
    packages: Vec<ManagedPackage>,
    db: &DatabaseManager,
    restore_tx: Option<watch::Sender<PackageRestoreStatus>>,
) -> Result<()> {
    // Environment check
    let is_root = nix::unistd::Uid::current().is_root();

    if !is_root {
        let err_msg = "APT installation requires root privileges.";
        warn!(pkg = "APT", error = err_msg; "");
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

    // Update package index
    info!(pkg = "APT", status = "updating index"; "");
    let mut update_command = Command::new("apt-get");
    update_command
        .env("DEBIAN_FRONTEND", "noninteractive")
        .arg("update");
    let update = process::run(update_command, restore_tx.clone()).await;
    match update {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let error = String::from_utf8_lossy(&output.stderr).into_owned();
            for pkg in &names_to_install {
                let _ = db
                    .update_package_status(pkg.id, PkgStatus::Failed, Some(error.clone()), None)
                    .await;
            }
            return Err(crate::error::Error::config(error));
        }
        Err(error) => {
            for pkg in &names_to_install {
                let _ = db
                    .update_package_status(pkg.id, PkgStatus::Failed, Some(error.to_string()), None)
                    .await;
            }
            return Err(crate::error::Error::config(error.to_string()));
        }
    }

    let pkg_names: Vec<String> = names_to_install
        .iter()
        .map(|p| {
            if let Some(ref ver) = p.target {
                format!("{}={}", p.name, ver)
            } else {
                p.name.clone()
            }
        })
        .collect();
    info!(pkg = "APT", status = "installing/upgrading", count = pkg_names.len(); "");

    let mut cmd = Command::new("apt-get");
    cmd.env("DEBIAN_FRONTEND", "noninteractive")
        .arg("install")
        .arg("-y")
        .arg("--no-install-recommends")
        .args(&pkg_names);

    let result = process::run(cmd, restore_tx).await;
    super::record_installation(db, names_to_install, super::PkgType::APT, result).await
}

pub(super) async fn installed_version(name: &str) -> Option<String> {
    let output = Command::new("dpkg-query")
        .args(["-W", "-f=${Version}", name])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.trim();
    (!version.is_empty()).then(|| version.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_apt_mirrors_leave_the_current_address_empty() {
        let source = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            source.path(),
            "deb https://mirror-a.example/debian stable main\ndeb https://mirror-a.example/debian stable-updates main\n",
        )
        .unwrap();
        assert_eq!(
            read_apt_mirror_from_files(vec![source.path().to_owned()]).unwrap(),
            Some("https://mirror-a.example".to_owned())
        );

        fs::write(
            source.path(),
            "deb https://mirror-a.example/debian stable main\ndeb https://mirror-b.example/debian stable-updates main\n",
        )
        .unwrap();
        assert_eq!(
            read_apt_mirror_from_files(vec![source.path().to_owned()]).unwrap(),
            None
        );
    }
}
