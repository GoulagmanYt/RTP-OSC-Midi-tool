use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::plugin_probe_paths::{
    is_safe_vst3_subdir, is_vst2_path, is_vst3_path, validate_vst3_bundle_interior,
};

pub fn detect_plugin_architecture(path: &Path) -> String {
    if is_vst2_path(path) {
        return read_pe_machine(path).unwrap_or("unknown".to_string());
    }
    if is_vst3_path(path) {
        return detect_vst3_architecture(path);
    }
    "unknown".to_string()
}

pub fn available_plugin_architectures(path: &Path) -> Vec<String> {
    if is_vst3_path(path) {
        if !validate_vst3_bundle_interior(path).unwrap_or(false) {
            return vec!["unknown".to_string()];
        }
        if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
            let mut architectures = Vec::new();
            if is_safe_vst3_subdir(&path.join("Contents").join("x86_64-win")) {
                architectures.push("x64".to_string());
            }
            if is_safe_vst3_subdir(&path.join("Contents").join("x86-win")) {
                architectures.push("x86".to_string());
            }
            if !architectures.is_empty() {
                return architectures;
            }
        }
    }
    vec![detect_plugin_architecture(path)]
}

pub fn detect_vst3_architecture(path: &Path) -> String {
    if !validate_vst3_bundle_interior(path).unwrap_or(false) {
        return "unknown".to_string();
    }
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return read_pe_machine(path).unwrap_or("unknown".to_string());
    }

    let has_x86 = is_safe_vst3_subdir(&path.join("Contents").join("x86-win"));
    let has_x64 = is_safe_vst3_subdir(&path.join("Contents").join("x86_64-win"));
    if cfg!(target_pointer_width = "32") && has_x86 {
        return "x86".to_string();
    }
    if cfg!(target_pointer_width = "64") && has_x64 {
        return "x64".to_string();
    }
    if has_x64 {
        return "x64".to_string();
    }
    if has_x86 {
        return "x86".to_string();
    }

    if let Some(binary) = find_first_vst3_binary(path) {
        return read_pe_machine(&binary).unwrap_or("unknown".to_string());
    }

    "unknown".to_string()
}

fn find_first_vst3_binary(path: &Path) -> Option<PathBuf> {
    let mut stack = vec![(path.to_path_buf(), 0usize)];
    let mut visited = std::collections::HashSet::new();
    if let Ok(canonical) = fs::canonicalize(path) {
        visited.insert(canonical);
    } else {
        visited.insert(path.to_path_buf());
    }
    while let Some((dir, depth)) = stack.pop() {
        if depth > 32 {
            continue;
        }
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let entry_path = entry.path();
            if crate::config::is_single_reparse_point_or_symlink(&entry_path).unwrap_or(true) {
                continue;
            }
            if fs::symlink_metadata(&entry_path).is_ok_and(|metadata| metadata.is_dir()) {
                if depth >= 8 {
                    continue;
                }
                if let Ok(canonical) = fs::canonicalize(&entry_path) {
                    if crate::config::is_unc_or_device_path(&canonical)
                        || !visited.insert(canonical)
                    {
                        continue;
                    }
                } else if crate::config::is_unc_or_device_path(&entry_path)
                    || !visited.insert(entry_path.clone())
                {
                    continue;
                }
                stack.push((entry_path, depth + 1));
                continue;
            }
            if is_vst3_path(&entry_path) {
                return Some(entry_path);
            }
        }
    }
    None
}

pub fn read_pe_machine(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut mz = [0u8; 2];
    file.read_exact(&mut mz).ok()?;
    if &mz != b"MZ" {
        return None;
    }

    file.seek(SeekFrom::Start(0x3c)).ok()?;
    let mut pe_offset = [0u8; 4];
    file.read_exact(&mut pe_offset).ok()?;
    let pe_offset = u32::from_le_bytes(pe_offset) as u64;

    file.seek(SeekFrom::Start(pe_offset)).ok()?;
    let mut signature = [0u8; 4];
    file.read_exact(&mut signature).ok()?;
    if &signature != b"PE\0\0" {
        return None;
    }

    let mut machine = [0u8; 2];
    file.read_exact(&mut machine).ok()?;
    Some(match u16::from_le_bytes(machine) {
        0x14c => "x86".to_string(),
        0x8664 => "x64".to_string(),
        value => format!("0x{value:04X}"),
    })
}

#[cfg(test)]
mod tests {
    use super::{available_plugin_architectures, detect_vst3_architecture};

    #[test]
    fn architecture_detection_accepts_regular_dual_arch_vst3_bundle() {
        let fixture = tempfile::tempdir().unwrap();
        let bundle = fixture.path().join("Good.vst3");
        std::fs::create_dir_all(bundle.join("Contents").join("x86_64-win")).unwrap();
        std::fs::create_dir_all(bundle.join("Contents").join("x86-win")).unwrap();
        assert_eq!(available_plugin_architectures(&bundle), vec!["x64", "x86"]);
    }

    #[test]
    #[cfg(windows)]
    fn architecture_detection_rejects_vst3_bundle_with_interior_junction() {
        use std::os::windows::process::CommandExt;

        let fixture = tempfile::tempdir().unwrap();
        let outside = fixture.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        let bundle = fixture.path().join("Evil.vst3");
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        let junction = bundle.join("Contents").join("x86_64-win");
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&outside)
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(output.status.success());

        let available = available_plugin_architectures(&bundle);
        let detected = detect_vst3_architecture(&bundle);
        std::fs::remove_dir(&junction).unwrap();

        assert_eq!(available, vec!["unknown"]);
        assert_eq!(detected, "unknown");
    }
}
