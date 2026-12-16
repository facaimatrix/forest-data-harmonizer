pub mod convert;
pub mod diagnostic;
pub mod export;
pub mod gfi_single;
pub mod i18n;
pub mod locations;
pub mod log;
pub mod lookup;
pub mod mapping;
pub mod reader;
pub mod schema;
pub mod summary;
pub mod tnrs;
pub mod transform;
pub mod validation;

pub use convert::{
    convert_batch, convert_file, convert_to_formats, BatchConvertResult, ConvertError,
    ConvertFileError, ConvertResult, TableFormat,
};
pub use diagnostic::{build_diagnostic_report, write_diagnostic_html, write_diagnostic_pdf, DiagnosticReport};
pub use schema::{
    field_def_by_name, gfi_single_export_columns, gfi_export_columns, gfi_field_defs, select_export_columns,
    with_expan, with_pa_hectares, with_plot_yr, pa_looks_like_square_meters, ExpanSpec, FieldDef,
    GateError, GateErrorItem, GfiField, InputGate,
};
pub use validation::{validate, ValidateOptions, ValidationReport, ValidationFinding, ValidationRule, Severity, RecommendedAction};
pub use lookup::{apply_lookup, lookup_gaps, LookupError, LookupReport};
pub use mapping::{ContributorMapping, ColumnMapping, StatusRemap, CensusType, PaUnit};
pub use summary::{build_dataset_summary, build_plots_summary};
pub use transform::{join_lookup, DeriveStatusSummary, FieldExpr, LookupValueCast};
