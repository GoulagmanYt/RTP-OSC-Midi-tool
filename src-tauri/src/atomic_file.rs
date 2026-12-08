use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_atomically(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if crate::config::has_reparse_point_or_symlink(path)? {
        return Err(std::io::Error::other(
            "refusing to write through symbolic link or reparse point",
        ));
    }
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target path has no parent",
        )
    })?;
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
        if crate::config::has_reparse_point_or_symlink(parent)? {
            return Err(std::io::Error::other(
                "refusing to write inside symlink or reparse point directory",
            ));
        }
    }
    let mut attempts = 0usize;
    let (temp_path, mut temp) = loop {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{}.{}.{}.{}.tmp",
            path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id(),
            sequence,
            uuid::Uuid::new_v4().simple()
        ));
        let mut open_opts = OpenOptions::new();
        open_opts.create_new(true).write(true);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::fs::OpenOptionsExt;
            open_opts.custom_flags(0x0020_0000);
        }
        match open_opts.open(&candidate) {
            Ok(file) => {
                if let Err(err) = crate::config::verify_handle_not_reparse(&file) {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(err);
                }
                break (candidate, file);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempts < 8 => {
                attempts += 1;
            }
            Err(error) => return Err(error),
        }
    };
    if let Err(error) = temp.write_all(data).and_then(|_| temp.sync_all()) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    drop(temp);
    let target_is_reparse = match crate::config::has_reparse_point_or_symlink(path) {
        Ok(is_reparse) => is_reparse,
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
    };
    let parent_is_reparse = if parent.as_os_str().is_empty() {
        false
    } else {
        match crate::config::has_reparse_point_or_symlink(parent) {
            Ok(is_reparse) => is_reparse,
            Err(error) => {
                let _ = fs::remove_file(&temp_path);
                return Err(error);
            }
        }
    };
    if target_is_reparse || parent_is_reparse {
        let _ = fs::remove_file(&temp_path);
        return Err(std::io::Error::other(
            "refusing to overwrite through symbolic link or reparse point",
        ));
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };

        let temp_wide: Vec<u16> = temp_path.as_os_str().encode_wide().chain(Some(0)).collect();
        let path_wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // MOVEFILE_WRITE_THROUGH keeps the replacement durable across sudden power loss.
        let result = unsafe {
            MoveFileExW(
                PCWSTR(temp_wide.as_ptr()),
                PCWSTR(path_wide.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if let Err(error) = result {
            let _ = fs::remove_file(&temp_path);
            return Err(std::io::Error::other(error));
        }
    }

    #[cfg(not(target_os = "windows"))]
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::write_atomically;

    #[cfg(target_os = "windows")]
    #[test]
    fn failed_replacement_keeps_the_last_valid_file_and_allows_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("config.yaml");
        write_atomically(&target, b"version: 4\nvalue: previous").unwrap();
        // Allow reading/writing but deny DELETE, as a reader holding the file can do.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&target)
            .unwrap();
        assert!(write_atomically(&target, b"version: 4\nvalue: next").is_err());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"version: 4\nvalue: previous"
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        drop(held);
        write_atomically(&target, b"version: 4\nvalue: next").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"version: 4\nvalue: next");
    }

    #[test]
    fn an_abandoned_partial_write_does_not_replace_the_last_valid_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("config.yaml");
        let store = crate::config::ConfigStore::with_path(target);
        let mut previous = crate::config::Config::default();
        previous.osc.listen_port = 9100;
        store.save(&previous).unwrap();
        // State left by termination before the atomic replacement.
        std::fs::write(
            directory.path().join(".config.yaml.abandoned.tmp"),
            b"version: 4\naudio: [",
        )
        .unwrap();
        assert_eq!(store.load(), previous);
        let mut next = previous;
        next.osc.listen_port = 9200;
        store.save(&next).unwrap();
        assert_eq!(store.load(), next);
    }

    #[test]
    fn replaces_existing_content_without_leaving_a_temp_file() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("config.yaml");

        write_atomically(&target, b"version: 1").expect("initial write");
        write_atomically(&target, b"version: 2").expect("replacement write");

        assert_eq!(
            std::fs::read(&target).expect("target contents"),
            b"version: 2"
        );
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("directory entries")
                .count(),
            1
        );
    }
}
