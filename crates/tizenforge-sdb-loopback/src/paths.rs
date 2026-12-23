use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

const TV_SHARED: &str = tizenforge_sdb::TV_SHARED_DIR;
const STATE_ENV: &str = "TIZENFORGE_STATE_DIR";

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

/// The folder for the vconf override journal. It is shared, so a crash recovery works from every app of the TV.
fn vconf_journal_dir() -> PathBuf {
    if let Some(directory) = env_path(STATE_ENV) {
        return directory.join("vconf-overrides");
    }
    PathBuf::from(TV_SHARED).join("vconf-overrides")
}

/// Creates a missing directory with `mode` and leaves existing directories unchanged.
fn create_dir(path: &Path, mode: u32) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{} is not a directory", path.display())));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        create_dir(parent, mode)?;
    }
    match std::fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(path)?;
            if metadata.is_dir() {
                Ok(())
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, format!("{} is not a directory", path.display())))
            }
        }
        Err(error) => Err(error),
    }
}

/// Creates the journal folder with the permissions that let every app of the TV use it.
pub(crate) fn ensure_vconf_journal_dir() -> std::io::Result<PathBuf> {
    let folder = vconf_journal_dir();
    if folder.parent() == Some(Path::new(TV_SHARED)) {
        create_dir(Path::new(TV_SHARED), 0o777)?;
    }
    create_dir(&folder, 0o777)?;
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_directory_permissions_are_unchanged() {
        let root = std::env::temp_dir().join(format!(
            "tizenforge-vconf-dirs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let parent = root.join("parent");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o711)).unwrap();
        create_dir(&parent.join("child"), 0o777).unwrap();
        assert_eq!(std::fs::metadata(&parent).unwrap().permissions().mode() & 0o7777, 0o711);
        let mode = std::fs::metadata(parent.join("child")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o777);
        let _ = std::fs::remove_dir_all(&root);
    }
}
