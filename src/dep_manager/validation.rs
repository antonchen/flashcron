//! Validation for package names, versions, and repository sources.

pub(super) fn apt_mirror(value: &str) -> std::io::Result<String> {
    let normalized = value.trim_end_matches('/');
    let pattern = regex::Regex::new(r"^https?://[A-Za-z0-9.-]+(?::[0-9]{1,5})?$")
        .expect("valid APT host pattern");
    if pattern.is_match(normalized) {
        Ok(normalized.to_owned())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Enter an HTTP or HTTPS mirror host without a path",
        ))
    }
}

/// Check the allowed characters in a package name.
#[must_use]
pub fn package_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

/// Check a version constraint before passing it to the installer.
#[must_use]
pub fn package_version(version: &str) -> bool {
    !version.is_empty()
        && version.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '.' | '-' | '_' | '+' | '=' | '<' | '>' | '~' | '^' | '*' | ','
                )
        })
}
pub(super) fn pip_index(index: &str) -> std::io::Result<()> {
    let pattern = regex::Regex::new(r"^https?://[^\s?#]+$").expect("valid PIP index pattern");
    if !pattern.is_match(index) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Enter a valid HTTP or HTTPS PIP index URL",
        ));
    }
    Ok(())
}
