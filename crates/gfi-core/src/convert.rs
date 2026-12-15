//! File-format conversion between rectangular table formats.
//!
//! Reads any supported input (CSV / TSV / TXT / XLSX / Parquet) via [`crate::reader`]
//! and writes CSV, TSV, Parquet, and/or XLSX without draft provenance stamps —
//! this is a utility conversion, not a GFI export.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::export::{
    write_csv_plain, write_parquet_plain, write_tsv_plain, write_xlsx_plain, ExportError,
};
use crate::reader::{read_file, ReadError};

#[derive(Debug, Error)]
pub enum ConvertError {
    #[error("{0}")]
    Read(#[from] ReadError),
    #[error("{0}")]
    Write(#[from] ExportError),
    #[error("unsupported output format '{0}'; expected csv, tsv, parquet, or xlsx")]
    UnsupportedFormat(String),
    #[error("no output formats selected")]
    NoFormats,
    #[error("no input files selected")]
    NoInputs,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Output table formats supported by the converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TableFormat {
    Csv,
    Tsv,
    Parquet,
    Xlsx,
}

impl TableFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            TableFormat::Csv => "csv",
            TableFormat::Tsv => "tsv",
            TableFormat::Parquet => "parquet",
            TableFormat::Xlsx => "xlsx",
        }
    }

    pub fn extension(self) -> &'static str {
        self.as_str()
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.trim().trim_start_matches('.').to_lowercase().as_str() {
            "csv" => Some(TableFormat::Csv),
            "tsv" => Some(TableFormat::Tsv),
            "parquet" => Some(TableFormat::Parquet),
            "xlsx" | "xls" => Some(TableFormat::Xlsx),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Result<Self, ConvertError> {
        Self::from_extension(s).ok_or_else(|| ConvertError::UnsupportedFormat(s.to_string()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvertResult {
    pub input: String,
    pub outputs: Vec<String>,
    pub row_count: usize,
    pub column_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConvertFileError {
    pub input: String,
    pub message: String,
}

/// Result of converting one or more input files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchConvertResult {
    pub results: Vec<ConvertResult>,
    pub errors: Vec<ConvertFileError>,
}

impl BatchConvertResult {
    pub fn ok_count(&self) -> usize {
        self.results.len()
    }

    pub fn error_count(&self) -> usize {
        self.errors.len()
    }

    pub fn output_count(&self) -> usize {
        self.results.iter().map(|r| r.outputs.len()).sum()
    }
}

/// Convert one table file to a single output path (format taken from the
/// destination extension).
pub fn convert_file(input: &Path, output: &Path) -> Result<ConvertResult, ConvertError> {
    let ext = output
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let format = TableFormat::parse(ext)?;
    convert_to_formats(
        input,
        output.parent().unwrap_or(Path::new(".")),
        stem_name(output),
        &[format],
    )
}

/// Convert one table file into one or more formats under `out_dir`.
///
/// Output files are named `{base_name}.{ext}` (e.g. `plots.parquet`).
pub fn convert_to_formats(
    input: &Path,
    out_dir: &Path,
    base_name: &str,
    formats: &[TableFormat],
) -> Result<ConvertResult, ConvertError> {
    if formats.is_empty() {
        return Err(ConvertError::NoFormats);
    }

    let df = read_file(input)?;
    let row_count = df.height();
    let column_count = df.width();

    std::fs::create_dir_all(out_dir)?;

    let mut outputs = Vec::with_capacity(formats.len());
    let mut unique = std::collections::HashSet::new();
    for fmt in formats {
        if !unique.insert(*fmt) {
            continue;
        }
        let path = out_dir.join(format!("{base_name}.{}", fmt.extension()));
        match fmt {
            TableFormat::Csv => write_csv_plain(df.clone(), &path)?,
            TableFormat::Tsv => write_tsv_plain(df.clone(), &path)?,
            TableFormat::Parquet => write_parquet_plain(df.clone(), &path)?,
            TableFormat::Xlsx => write_xlsx_plain(df.clone(), &path)?,
        }
        outputs.push(path.to_string_lossy().into_owned());
    }

    Ok(ConvertResult {
        input: input.to_string_lossy().into_owned(),
        outputs,
        row_count,
        column_count,
    })
}

/// Convert many table files into the same set of formats under `out_dir`.
///
/// Each input keeps its own stem as the output base name. Duplicate stems in
/// the batch are disambiguated (`name`, `name_2`, …). Failures for individual
/// files are collected in [`BatchConvertResult::errors`]; successful writes
/// still appear in [`BatchConvertResult::results`].
pub fn convert_batch(
    inputs: &[&Path],
    out_dir: &Path,
    formats: &[TableFormat],
) -> Result<BatchConvertResult, ConvertError> {
    if inputs.is_empty() {
        return Err(ConvertError::NoInputs);
    }
    if formats.is_empty() {
        return Err(ConvertError::NoFormats);
    }

    std::fs::create_dir_all(out_dir)?;

    let mut used_bases: HashMap<String, usize> = HashMap::new();
    let mut results = Vec::new();
    let mut errors = Vec::new();

    for input in inputs {
        let desired = stem_name(input).to_string();
        let base = unique_base_name(&desired, &mut used_bases);
        match convert_to_formats(input, out_dir, &base, formats) {
            Ok(r) => results.push(r),
            Err(e) => errors.push(ConvertFileError {
                input: input.to_string_lossy().into_owned(),
                message: e.to_string(),
            }),
        }
    }

    Ok(BatchConvertResult { results, errors })
}

fn unique_base_name(desired: &str, used: &mut HashMap<String, usize>) -> String {
    let key = desired.to_ascii_lowercase();
    let n = used.entry(key).or_insert(0);
    *n += 1;
    if *n == 1 {
        desired.to_string()
    } else {
        format!("{desired}_{n}")
    }
}

fn stem_name(path: &Path) -> &str {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("converted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_csv(path: &Path, body: &str) {
        let mut f = std::fs::File::create(path).unwrap();
        writeln!(f, "{body}").unwrap();
    }

    #[test]
    fn csv_to_parquet_roundtrip_shape() {
        let dir = std::env::temp_dir().join("gfi_convert_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let csv_path = dir.join("in.csv");
        write_csv(&csv_path, "PlotID,YR,DBH\nP1,2010,12.5\nP1,2011,13.0");
        let out = convert_to_formats(
            &csv_path,
            &dir,
            "out",
            &[TableFormat::Parquet, TableFormat::Xlsx, TableFormat::Tsv],
        )
        .expect("convert");
        assert_eq!(out.row_count, 2);
        assert_eq!(out.column_count, 3);
        assert_eq!(out.outputs.len(), 3);
        assert!(dir.join("out.parquet").exists());
        assert!(dir.join("out.xlsx").exists());
        assert!(dir.join("out.tsv").exists());

        let back = convert_file(&dir.join("out.parquet"), &dir.join("back.csv")).unwrap();
        assert_eq!(back.row_count, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_empty_formats() {
        let err = convert_to_formats(Path::new("x.csv"), Path::new("."), "x", &[]).unwrap_err();
        assert!(matches!(err, ConvertError::NoFormats));
    }

    #[test]
    fn batch_converts_multiple_files() {
        let dir = std::env::temp_dir().join("gfi_convert_batch_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let a = dir.join("a.csv");
        let b = dir.join("b.csv");
        write_csv(&a, "x,y\n1,2");
        write_csv(&b, "x,y\n3,4\n5,6");

        let batch = convert_batch(
            &[&a, &b],
            &dir.join("out"),
            &[TableFormat::Parquet, TableFormat::Csv],
        )
        .expect("batch");
        assert_eq!(batch.ok_count(), 2);
        assert_eq!(batch.error_count(), 0);
        assert_eq!(batch.output_count(), 4);
        assert!(dir.join("out").join("a.parquet").exists());
        assert!(dir.join("out").join("b.parquet").exists());
        assert_eq!(batch.results[0].row_count, 1);
        assert_eq!(batch.results[1].row_count, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_disambiguates_duplicate_stems() {
        let dir = std::env::temp_dir().join("gfi_convert_dup_test");
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("sub");
        let _ = std::fs::create_dir_all(&sub);
        let a = dir.join("plots.csv");
        let b = sub.join("plots.csv");
        write_csv(&a, "x\n1");
        write_csv(&b, "x\n2");

        let batch = convert_batch(&[&a, &b], &dir.join("out"), &[TableFormat::Csv]).unwrap();
        assert_eq!(batch.ok_count(), 2);
        assert!(dir.join("out").join("plots.csv").exists());
        assert!(dir.join("out").join("plots_2.csv").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_collects_per_file_errors() {
        let dir = std::env::temp_dir().join("gfi_convert_err_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let ok = dir.join("ok.csv");
        write_csv(&ok, "x\n1");
        let missing = dir.join("missing.csv");

        let batch = convert_batch(&[&ok, &missing], &dir.join("out"), &[TableFormat::Parquet]).unwrap();
        assert_eq!(batch.ok_count(), 1);
        assert_eq!(batch.error_count(), 1);
        assert!(batch.errors[0].input.contains("missing.csv"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
