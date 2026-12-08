use crate::{error::CommandError, tauri::state::AppState};

use super::service_common::{build_diagnostic_export, io_to_error, runtime_error};

pub fn export_diagnostics(path: String, state: &AppState) -> Result<(), CommandError> {
    let validated = crate::config::validate_local_file_path(&path, &["json"])
        .map_err(|err| runtime_error("runtime.export-diagnostics-invalid-path", err))?;
    if crate::config::has_reparse_point_or_symlink(&validated)
        .map_err(|err| io_to_error("runtime.export-diagnostics-failed", "runtime", err))?
    {
        return Err(runtime_error(
            "runtime.export-diagnostics-invalid-path",
            "Refusing to overwrite symbolic link or reparse point",
        ));
    }
    let payload = build_diagnostic_export(state);
    let json = serde_json::to_string_pretty(&payload)
        .map_err(|err| runtime_error("runtime.diagnostics-serialize-failed", err.to_string()))?;
    crate::atomic_file::write_atomically(&validated, json.as_bytes())
        .map_err(|err| io_to_error("runtime.export-diagnostics-failed", "runtime", err))
}
