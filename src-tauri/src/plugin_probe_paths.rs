use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_VST3_PLUGIN_DIR: &str = "C:\\Program Files\\Common Files\\VST3";
pub const DEFAULT_VST2_PLUGIN_DIR: &str = "C:\\Program Files\\VSTPlugins";
pub const STEINBERG_VST2_PLUGIN_DIR: &str = "C:\\Program Files\\Steinberg\\VstPlugins";
pub const COMMON_VST2_PLUGIN_DIR: &str = "C:\\Program Files\\Common Files\\VST2";
pub const COMMON_STEINBERG_VST2_PLUGIN_DIR: &str =
    "C:\\Program Files\\Common Files\\Steinberg\\VST2";
pub const DEFAULT_VST3_PLUGIN_DIR_X86: &str = "C:\\Program Files (x86)\\Common Files\\VST3";
pub const DEFAULT_VST2_PLUGIN_DIR_X86: &str = "C:\\Program Files (x86)\\VSTPlugins";
pub const STEINBERG_VST2_PLUGIN_DIR_X86: &str = "C:\\Program Files (x86)\\Steinberg\\VstPlugins";
pub const COMMON_VST2_PLUGIN_DIR_X86: &str = "C:\\Program Files (x86)\\Common Files\\VST2";
pub const COMMON_STEINBERG_VST2_PLUGIN_DIR_X86: &str =
    "C:\\Program Files (x86)\\Common Files\\Steinberg\\VST2";

pub fn default_vst_scan_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for raw in [
        DEFAULT_VST3_PLUGIN_DIR,
        DEFAULT_VST2_PLUGIN_DIR,
        STEINBERG_VST2_PLUGIN_DIR,
        COMMON_VST2_PLUGIN_DIR,
        COMMON_STEINBERG_VST2_PLUGIN_DIR,
        DEFAULT_VST3_PLUGIN_DIR_X86,
        DEFAULT_VST2_PLUGIN_DIR_X86,
        STEINBERG_VST2_PLUGIN_DIR_X86,
        COMMON_VST2_PLUGIN_DIR_X86,
        COMMON_STEINBERG_VST2_PLUGIN_DIR_X86,
    ] {
        let path = PathBuf::from(raw);
        if path.exists() && !roots.iter().any(|existing| existing == &path) {
            roots.push(path);
        }
    }
    roots
}

pub fn is_vst2_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("dll") || ext.eq_ignore_ascii_case("vst"))
        .unwrap_or(false)
}

pub fn is_vst3_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("vst3"))
        .unwrap_or(false)
}

enum BundleEntryCheck {
    Missing,
    Disallowed,
    Valid(fs::Metadata),
}

fn check_non_reparse_local_entry(path: &Path) -> std::io::Result<BundleEntryCheck> {
    if crate::config::is_unc_or_device_path(path) {
        return Ok(BundleEntryCheck::Disallowed);
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BundleEntryCheck::Missing);
        }
        Err(error) => return Err(error),
    };
    if crate::config::is_single_reparse_point_or_symlink(path)? {
        return Ok(BundleEntryCheck::Disallowed);
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        if crate::config::is_unc_or_device_path(&canonical) {
            return Ok(BundleEntryCheck::Disallowed);
        }
    }
    Ok(BundleEntryCheck::Valid(metadata))
}

pub(crate) fn is_safe_vst3_subdir(path: &Path) -> bool {
    matches!(
        check_non_reparse_local_entry(path),
        Ok(BundleEntryCheck::Valid(metadata)) if metadata.is_dir()
    )
}

/// Validates that a `.vst3` file or bundle directory and its interior layout
/// (`Contents`, `Contents\x86_64-win`, `Contents\x86-win`, and direct entries
/// including `<bundle_file_name>`) contain no disallowed symlinks/reparse
/// points and do not resolve to UNC or device paths.
pub(crate) fn validate_vst3_bundle_interior(bundle: &Path) -> std::io::Result<bool> {
    let metadata = match check_non_reparse_local_entry(bundle)? {
        BundleEntryCheck::Valid(metadata) => metadata,
        BundleEntryCheck::Missing | BundleEntryCheck::Disallowed => return Ok(false),
    };
    if !is_vst3_path(bundle) || metadata.is_file() {
        return Ok(true);
    }
    if !metadata.is_dir() {
        return Ok(false);
    }

    for entry in fs::read_dir(bundle)? {
        let entry = entry?;
        if matches!(
            check_non_reparse_local_entry(&entry.path())?,
            BundleEntryCheck::Disallowed
        ) {
            return Ok(false);
        }
    }

    let contents = bundle.join("Contents");
    match check_non_reparse_local_entry(&contents)? {
        BundleEntryCheck::Disallowed => return Ok(false),
        BundleEntryCheck::Missing => return Ok(true),
        BundleEntryCheck::Valid(contents_meta) => {
            if !contents_meta.is_dir() {
                return Ok(true);
            }
        }
    }

    for entry in fs::read_dir(&contents)? {
        let entry = entry?;
        if matches!(
            check_non_reparse_local_entry(&entry.path())?,
            BundleEntryCheck::Disallowed
        ) {
            return Ok(false);
        }
    }

    let bundle_file_name = bundle.file_name();
    for arch_dir_name in ["x86_64-win", "x86-win"] {
        let arch_dir = contents.join(arch_dir_name);
        match check_non_reparse_local_entry(&arch_dir)? {
            BundleEntryCheck::Disallowed => return Ok(false),
            BundleEntryCheck::Missing => continue,
            BundleEntryCheck::Valid(arch_meta) => {
                if !arch_meta.is_dir() {
                    continue;
                }
            }
        }
        if let Some(file_name) = bundle_file_name {
            let expected_binary = arch_dir.join(file_name);
            if matches!(
                check_non_reparse_local_entry(&expected_binary)?,
                BundleEntryCheck::Disallowed
            ) {
                return Ok(false);
            }
        }
        for entry in fs::read_dir(&arch_dir)? {
            let entry = entry?;
            if matches!(
                check_non_reparse_local_entry(&entry.path())?,
                BundleEntryCheck::Disallowed
            ) {
                return Ok(false);
            }
        }
    }

    Ok(true)
}

pub fn scan_plugin_candidates(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut visited_dirs = HashSet::new();
    let mut visited_plugins = HashSet::new();
    scan_dir(root, &mut out, &mut visited_dirs, &mut visited_plugins, 0);
    out
}

#[derive(Hash, PartialEq, Eq)]
pub(super) enum PluginIdentity {
    #[cfg(windows)]
    File {
        volume: u32,
        index: u64,
    },
    Path(PathBuf),
}

pub(super) fn plugin_identity(path: &Path) -> PluginIdentity {
    #[cfg(windows)]
    {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
            },
        };
        // Open the target, including VST3 bundle directories. Volume + file
        // index also identify hard links, which canonical path spelling cannot.
        if let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(path)
        {
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
                .is_ok()
            {
                return PluginIdentity::File {
                    volume: info.dwVolumeSerialNumber,
                    index: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
                };
            }
        }
    }
    PluginIdentity::Path(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn scan_dir(
    root: &Path,
    out: &mut Vec<PathBuf>,
    visited_dirs: &mut HashSet<PathBuf>,
    visited_plugins: &mut HashSet<PluginIdentity>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    if let Ok(canonical) = fs::canonicalize(root) {
        if crate::config::is_unc_or_device_path(&canonical) || !visited_dirs.insert(canonical) {
            return;
        }
    } else if crate::config::is_unc_or_device_path(root) || !visited_dirs.insert(root.to_path_buf())
    {
        return;
    }

    let Ok(read_dir) = fs::read_dir(root) else {
        return;
    };

    for entry in read_dir.flatten() {
        let path = entry.path();
        if crate::config::is_single_reparse_point_or_symlink(&path).unwrap_or(true) {
            continue;
        }
        if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
            // A selected root may itself be a junction, but never descend into
            // directory reparse points found underneath it. This also bounds
            // traversal when canonicalization cannot resolve a junction cycle.
            if is_vst3_path(&path) {
                if validate_vst3_bundle_interior(&path).unwrap_or(false)
                    && visited_plugins.insert(plugin_identity(&path))
                {
                    out.push(path);
                }
            } else {
                scan_dir(&path, out, visited_dirs, visited_plugins, depth + 1);
            }
            continue;
        }

        if (is_vst2_path(&path) || is_vst3_path(&path))
            && visited_plugins.insert(plugin_identity(&path))
        {
            out.push(path);
        }
    }
}

pub fn normalize_path(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_lowercase()
}

/// Returns the path spelling passed to third-party plugin loaders.
///
/// OSCMidi keeps canonical paths for identity and caching, but some legacy
/// Windows plugins parse the Win32 verbatim prefix (`\\?\`) themselves and
/// crash before returning an instance.
pub fn native_plugin_load_path(path: &Path) -> PathBuf {
    let value = path.to_string_lossy();
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = value.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

pub fn plugin_name(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

pub fn unique_existing_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen_paths = HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        let key = normalize_path(root);
        if seen_paths.insert(key) {
            out.push(root.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::native_plugin_load_path;
    use std::path::{Path, PathBuf};

    #[test]
    fn strips_windows_verbatim_drive_prefix_for_native_loaders() {
        assert_eq!(
            native_plugin_load_path(Path::new(r"\\?\C:\VST\Church Organ.dll")),
            PathBuf::from(r"C:\VST\Church Organ.dll")
        );
    }

    #[test]
    fn converts_windows_verbatim_unc_prefix_for_native_loaders() {
        assert_eq!(
            native_plugin_load_path(Path::new(r"\\?\UNC\server\share\Piano.vst3")),
            PathBuf::from(r"\\server\share\Piano.vst3")
        );
    }

    #[test]
    fn preserves_normal_native_plugin_path() {
        let path = Path::new(r"C:\VST\Piano.vst3");
        assert_eq!(native_plugin_load_path(path), path);
    }

    #[test]
    fn validate_vst3_bundle_interior_rejects_unc_path() {
        assert!(
            !super::validate_vst3_bundle_interior(Path::new(r"\\server\share\Evil.vst3")).unwrap()
        );
    }

    #[test]
    fn validate_vst3_bundle_interior_accepts_regular_bundle() {
        let fixture = tempfile::tempdir().unwrap();
        let bundle = fixture.path().join("Good.vst3");
        let binary_dir = bundle.join("Contents").join("x86_64-win");
        std::fs::create_dir_all(&binary_dir).unwrap();
        std::fs::write(binary_dir.join("Good.vst3"), b"MZ").unwrap();

        assert!(super::validate_vst3_bundle_interior(&bundle).unwrap());
        assert_eq!(super::scan_plugin_candidates(fixture.path()), vec![bundle]);
    }

    #[cfg(windows)]
    fn create_windows_junction(link: &Path, target: &Path) {
        use std::os::windows::process::CommandExt;
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[cfg(windows)]
    fn validate_vst3_bundle_interior_rejects_contents_junction() {
        let fixture = tempfile::tempdir().unwrap();
        let scan_root = fixture.path().join("scan");
        let outside = fixture.path().join("outside");
        let bundle = scan_root.join("Evil.vst3");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::create_dir_all(outside.join("x86_64-win")).unwrap();
        std::fs::write(outside.join("x86_64-win").join("Evil.vst3"), b"MZ").unwrap();

        let junction = bundle.join("Contents");
        create_windows_junction(&junction, &outside);

        let valid = super::validate_vst3_bundle_interior(&bundle).unwrap();
        let scanned = super::scan_plugin_candidates(&scan_root);
        std::fs::remove_dir(&junction).unwrap();

        assert!(!valid, "interior Contents junction must be rejected");
        assert!(scanned.is_empty());
    }

    #[test]
    #[cfg(windows)]
    fn validate_vst3_bundle_interior_rejects_arch_dir_and_binary_junctions() {
        let fixture = tempfile::tempdir().unwrap();
        let scan_root = fixture.path().join("scan");
        let outside = fixture.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("Evil.vst3"), b"MZ").unwrap();

        // Case 1: Contents\x86_64-win is a junction.
        let arch_bundle = scan_root.join("EvilArch.vst3");
        std::fs::create_dir_all(arch_bundle.join("Contents")).unwrap();
        let arch_junction = arch_bundle.join("Contents").join("x86_64-win");
        create_windows_junction(&arch_junction, &outside);
        let arch_valid = super::validate_vst3_bundle_interior(&arch_bundle).unwrap();
        let arch_scanned = super::scan_plugin_candidates(&scan_root);
        std::fs::remove_dir(&arch_junction).unwrap();
        assert!(!arch_valid, "interior arch-dir junction must be rejected");
        assert!(arch_scanned.is_empty());

        // Case 2: Contents\x86-win\EvilBin.vst3 is a junction.
        std::fs::remove_dir_all(&arch_bundle).unwrap();
        let bin_bundle = scan_root.join("EvilBin.vst3");
        let x86_dir = bin_bundle.join("Contents").join("x86-win");
        std::fs::create_dir_all(&x86_dir).unwrap();
        let bin_junction = x86_dir.join("EvilBin.vst3");
        create_windows_junction(&bin_junction, &outside);
        let bin_valid = super::validate_vst3_bundle_interior(&bin_bundle).unwrap();
        let bin_scanned = super::scan_plugin_candidates(&scan_root);
        std::fs::remove_dir(&bin_junction).unwrap();
        assert!(!bin_valid, "interior binary junction must be rejected");
        assert!(bin_scanned.is_empty());
    }
}
