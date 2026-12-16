//! Attach per-row values (plot area, coordinates) from a lookup table.
//!
//! The key can be any column the two tables share: a plot ID, or a plot-type /
//! stratum / size-class code when several plot sizes are in use.

use polars::prelude::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// How many example keys to carry in messages and reports.
const MAX_EXAMPLES: usize = 10;

#[derive(Debug, Error)]
pub enum LookupError {
    #[error("column '{0}' not found in the data")]
    MissingMainColumn(String),
    #[error("column '{0}' not found in the lookup table")]
    MissingLookupColumn(String),
    #[error("lookup table has conflicting rows for the same key: {0}")]
    ConflictingKeys(String),
    #[error("lookup column '{column}' has values that are not numbers: {examples}")]
    NotNumeric { column: String, examples: String },
    #[error("Polars error: {0}")]
    Polars(#[from] PolarsError),
}

/// Rows that did not receive a value from the lookup.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct LookupReport {
    pub key_column: String,
    /// Rows whose key is blank or absent from the lookup table.
    pub unmatched_rows: usize,
    /// Up to 10 distinct unmatched keys.
    pub unmatched_keys: Vec<String>,
    /// Target columns left blank on at least one *matched* row, with row counts.
    pub blank_values: Vec<(String, usize)>,
}

impl LookupReport {
    pub fn is_clean(&self) -> bool {
        self.unmatched_rows == 0 && self.blank_values.is_empty()
    }
}

/// Keys and numbers as trimmed text, so CSV, XLSX and Parquet inputs compare.
pub(crate) fn text_column(df: &DataFrame, name: &str) -> PolarsResult<Vec<Option<String>>> {
    let col = df.column(name)?.cast(&DataType::String)?;
    Ok(col
        .str()?
        .into_iter()
        .map(|v| {
            v.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect())
}

/// Accepts a single decimal comma ("0,04"), common in es / pt spreadsheets.
pub(crate) fn parse_number(s: &str) -> Option<f64> {
    let normalized = match s.split_once(',') {
        // "1,000" is ambiguous (thousands or decimals) unless it starts "0,".
        Some((int, frac)) if !s.contains('.') && (frac.len() != 3 || int == "0") => {
            format!("{int}.{frac}")
        }
        _ => s.to_string(),
    };
    normalized.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn examples<'a>(items: impl Iterator<Item = &'a String>) -> String {
    items.take(MAX_EXAMPLES).cloned().collect::<Vec<_>>().join(", ")
}

/// Report the rows a lookup join leaves without a value, without changing the
/// data: main rows whose key is blank or missing from the lookup table, and
/// matched rows whose lookup cell is blank. Values are not parsed, so this
/// works for year lookups as well as numeric ones.
pub fn lookup_gaps(
    main: &DataFrame,
    lookup: &DataFrame,
    main_key: &str,
    lookup_key: &str,
    value_col: &str,
    target_col: &str,
) -> Result<LookupReport, LookupError> {
    let main_keys = text_column(main, main_key)
        .map_err(|_| LookupError::MissingMainColumn(main_key.to_string()))?;
    let lookup_keys = text_column(lookup, lookup_key)
        .map_err(|_| LookupError::MissingLookupColumn(lookup_key.to_string()))?;
    let values = text_column(lookup, value_col)
        .map_err(|_| LookupError::MissingLookupColumn(value_col.to_string()))?;

    // Key -> has a usable value. The first non-blank value wins, as in the join.
    let mut table: BTreeMap<&str, bool> = BTreeMap::new();
    for (key, value) in lookup_keys.iter().zip(&values) {
        if let Some(key) = key {
            let entry = table.entry(key).or_insert(false);
            *entry |= value.is_some();
        }
    }

    let mut report = LookupReport { key_column: main_key.to_string(), ..Default::default() };
    let mut unmatched = BTreeSet::new();
    let mut blank = 0usize;
    for key in &main_keys {
        match key.as_deref().map(|k| (k, table.get(k))) {
            Some((_, Some(true))) => {}
            Some((_, Some(false))) => blank += 1,
            Some((k, None)) => {
                report.unmatched_rows += 1;
                unmatched.insert(k.to_string());
            }
            None => report.unmatched_rows += 1,
        }
    }
    report.unmatched_keys = unmatched.into_iter().take(MAX_EXAMPLES).collect();
    if blank > 0 {
        report.blank_values.push((target_col.to_string(), blank));
    }
    Ok(report)
}

impl LookupReport {
    /// Fold another entry's report in (all entries usually share one key column).
    pub fn merge(&mut self, other: LookupReport) {
        if self.key_column.is_empty() {
            self.key_column = other.key_column;
        }
        self.unmatched_rows = self.unmatched_rows.max(other.unmatched_rows);
        for k in other.unmatched_keys {
            if !self.unmatched_keys.contains(&k) && self.unmatched_keys.len() < MAX_EXAMPLES {
                self.unmatched_keys.push(k);
            }
        }
        self.blank_values.extend(other.blank_values);
    }
}

/// Add one Float64 column per `(lookup_column, target_column)` pair, matching
/// `main_key` to `lookup_key`. Row order and row count are unchanged; an
/// existing column with a target name is replaced.
pub fn apply_lookup(
    main: &DataFrame,
    lookup: &DataFrame,
    main_key: &str,
    lookup_key: &str,
    values: &[(String, String)],
) -> Result<(DataFrame, LookupReport), LookupError> {
    let main_keys = text_column(main, main_key)
        .map_err(|_| LookupError::MissingMainColumn(main_key.to_string()))?;
    let lookup_keys = text_column(lookup, lookup_key)
        .map_err(|_| LookupError::MissingLookupColumn(lookup_key.to_string()))?;

    let mut value_cols: Vec<Vec<Option<f64>>> = Vec::with_capacity(values.len());
    for (source, _) in values {
        let raw = text_column(lookup, source)
            .map_err(|_| LookupError::MissingLookupColumn(source.clone()))?;
        let mut bad = BTreeSet::new();
        let parsed = raw
            .iter()
            .map(|v| {
                let text = v.as_deref()?;
                let number = parse_number(text);
                if number.is_none() {
                    bad.insert(text.to_string());
                }
                number
            })
            .collect();
        if !bad.is_empty() {
            return Err(LookupError::NotNumeric {
                column: source.clone(),
                examples: examples(bad.iter()),
            });
        }
        value_cols.push(parsed);
    }

    // Repeated identical rows are harmless; differing ones are ambiguous.
    let mut table: BTreeMap<&str, Vec<Option<f64>>> = BTreeMap::new();
    let mut conflicts = BTreeSet::new();
    for (i, key) in lookup_keys.iter().enumerate() {
        let Some(key) = key else { continue };
        let row: Vec<Option<f64>> = value_cols.iter().map(|c| c[i]).collect();
        if let Some(previous) = table.insert(key, row.clone()) {
            if previous != row {
                conflicts.insert(key.clone());
            }
        }
    }
    if !conflicts.is_empty() {
        return Err(LookupError::ConflictingKeys(examples(conflicts.iter())));
    }

    let matches: Vec<Option<&Vec<Option<f64>>>> = main_keys
        .iter()
        .map(|k| k.as_deref().and_then(|k| table.get(k)))
        .collect();

    let mut report = LookupReport {
        key_column: main_key.to_string(),
        ..Default::default()
    };
    let mut unmatched = BTreeSet::new();
    for (key, hit) in main_keys.iter().zip(&matches) {
        if hit.is_none() {
            report.unmatched_rows += 1;
            unmatched.insert(key.clone().unwrap_or_else(|| "(blank)".into()));
        }
    }
    report.unmatched_keys = unmatched.into_iter().take(MAX_EXAMPLES).collect();

    let mut out = main.clone();
    for (j, (_, target)) in values.iter().enumerate() {
        let column: Vec<Option<f64>> = matches.iter().map(|m| m.and_then(|row| row[j])).collect();
        let blank = matches
            .iter()
            .filter(|m| m.is_some_and(|row| row[j].is_none()))
            .count();
        if blank > 0 {
            report.blank_values.push((target.clone(), blank));
        }
        out.with_column(Series::new(target.as_str().into(), column))?;
    }

    Ok((out, report))
}

#[cfg(test)]
mod tests {
    #[test]
    fn gaps_report_unmatched_and_blank() {
        let main = df!("plot" => ["a", "b", "c", " "]).unwrap();
        let lookup = df!("key" => ["a", "b"], "area" => [Some(1.0), None]).unwrap();
        let r = lookup_gaps(&main, &lookup, "plot", "key", "area", "PA").unwrap();
        assert_eq!(r.unmatched_rows, 2);
        assert_eq!(r.unmatched_keys, vec!["c".to_string()]);
        assert_eq!(r.blank_values, vec![("PA".to_string(), 1)]);
    }

    use super::*;

    fn frame(cols: &[(&str, &[Option<&str>])]) -> DataFrame {
        DataFrame::new(
            cols.iter()
                .map(|(n, v)| Column::from(Series::new((*n).into(), v.to_vec())))
                .collect(),
        )
        .unwrap()
    }

    fn pa() -> Vec<(String, String)> {
        vec![("area".into(), "PA".into())]
    }

    fn values(df: &DataFrame, name: &str) -> Vec<Option<f64>> {
        df.column(name).unwrap().f64().unwrap().into_iter().collect()
    }

    #[test]
    fn assigns_plot_size_by_type_keeping_order_and_reporting_gaps() {
        let main = frame(&[(
            "type",
            &[Some("big"), Some(" small "), Some("odd"), None, Some("big")],
        )]);
        let lookup = frame(&[
            ("code", &[Some("small"), Some("big")]),
            ("area", &[Some("0,04"), Some("1")]),
        ]);
        let (out, report) = apply_lookup(&main, &lookup, "type", "code", &pa()).unwrap();
        assert_eq!(
            values(&out, "PA"),
            vec![Some(1.0), Some(0.04), None, None, Some(1.0)]
        );
        assert_eq!(report.unmatched_rows, 2);
        assert_eq!(report.unmatched_keys, vec!["(blank)", "odd"]);
    }

    #[test]
    fn replaces_existing_target_column() {
        let main = frame(&[("plot", &[Some("A")]), ("PA", &[Some("99")])]);
        let lookup = frame(&[("plot", &[Some("A")]), ("area", &[Some("0.5")])]);
        let (out, report) = apply_lookup(&main, &lookup, "plot", "plot", &pa()).unwrap();
        assert_eq!(values(&out, "PA"), vec![Some(0.5)]);
        assert_eq!(out.width(), 2);
        assert!(report.is_clean());
    }

    #[test]
    fn conflicting_duplicate_keys_are_rejected_identical_ones_are_not() {
        let main = frame(&[("plot", &[Some("A")])]);
        let same = frame(&[("plot", &[Some("A"), Some("A")]), ("area", &[Some("1"), Some("1.0")])]);
        let (out, _) = apply_lookup(&main, &same, "plot", "plot", &pa()).unwrap();
        assert_eq!(out.height(), 1);
        let differ = frame(&[("plot", &[Some("A"), Some("A")]), ("area", &[Some("1"), Some("2")])]);
        assert!(matches!(
            apply_lookup(&main, &differ, "plot", "plot", &pa()),
            Err(LookupError::ConflictingKeys(_))
        ));
    }

    #[test]
    fn non_numeric_area_is_rejected() {
        let main = frame(&[("plot", &[Some("A")])]);
        for bad in ["1 ha", "1,000"] {
            let lookup = frame(&[("plot", &[Some("A")]), ("area", &[Some(bad)])]);
            assert!(matches!(
                apply_lookup(&main, &lookup, "plot", "plot", &pa()),
                Err(LookupError::NotNumeric { .. })
            ));
        }
    }
}
