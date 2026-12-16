use std::sync::Mutex;

use gfi_core::diagnostic::DiagnosticReport;
use gfi_core::lookup::LookupReport;
use gfi_core::mapping::ContributorMapping;
use gfi_core::validation::ValidationReport;
use polars::prelude::DataFrame;

/// In-memory state for the current wizard session.
/// One session = one loaded file moving through the 6-step guided flow.
pub struct SessionState {
    pub raw_df: DataFrame,
    pub file_path: String,
    /// Set after the contributor completes the column-mapping step.
    pub mapped_df: Option<DataFrame>,
    pub mapping: Option<ContributorMapping>,
    /// Rows a lookup table could not fill; written to the curation log.
    pub lookup_report: Option<LookupReport>,
    /// Curation-log line written when coordinates were re-read against the country.
    pub coordinate_note: Option<String>,
    /// Set after the validation step is run.
    pub validation_report: Option<ValidationReport>,
    /// Facai-style diagnostic report (GFI / GFI).
    pub diagnostic_report: Option<DiagnosticReport>,
}

/// Shared application state held by Tauri across IPC calls.
#[derive(Default)]
pub struct AppState {
    pub session: Mutex<Option<SessionState>>,
}
