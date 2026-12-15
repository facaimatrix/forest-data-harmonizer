//! Single-inventory export.
//!
//! The single-inventory table is the paired table without Status and Prev* lag columns.

use polars::prelude::*;

use crate::schema::{
    gfi_single_export_columns, gfi_single_hidden_columns, select_export_columns, with_plot_yr, STATUS_ALIVE,
};

/// Convert a cleaned paired frame to the single-inventory table.
///
/// - Optionally keeps only Status == "0" (alive) rows
/// - Drops Status / Prev* pairing columns
/// - Deduplicates on (PlotID, TreeID, YR)
pub fn gfi_to_single(lf: LazyFrame, keep_alive_only: bool) -> PolarsResult<DataFrame> {
    let lf = if keep_alive_only {
        lf.filter(col("Status").cast(DataType::String).eq(lit(STATUS_ALIVE)))
    } else {
        lf
    };

    let df = lf.collect()?;
    let df = with_plot_yr(df)?;
    let df = select_export_columns(df, gfi_single_export_columns(), gfi_single_hidden_columns())?;

    df.unique_stable(
        Some(&["PlotID".into(), "TreeID".into(), "YR".into()]),
        UniqueKeepStrategy::First,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_gfi() -> DataFrame {
        DataFrame::new(vec![
            Column::from(Series::new("PlotID".into(), &["P1", "P1", "P1"])),
            Column::from(Series::new("TreeID".into(), &["T1", "T1", "T2"])),
            Column::from(Series::new("YR".into(), &[2010u32, 2015, 2015])),
            Column::from(Series::new(
                "PrevYR".into(),
                &[None, Some(2010u32), None],
            )),
            Column::from(Series::new("Status".into(), &["0", "0", "1"])),
            Column::from(Series::new(
                "DBH".into(),
                &[Some(10.0f64), Some(11.0), None],
            )),
            Column::from(Series::new("PA".into(), &[1.0f64, 1.0, 1.0])),
            Column::from(Series::new(
                "Latitude".into(),
                &[Some(-1.0f64), Some(-1.0), Some(-1.0)],
            )),
            Column::from(Series::new(
                "Longitude".into(),
                &[Some(30.0f64), Some(30.0), Some(30.0)],
            )),
            Column::from(Series::new(
                "Species".into(),
                &["sp_a", "sp_a", "sp_b"],
            )),
        ])
        .unwrap()
    }

    #[test]
    fn gfi_single_keeps_alive_only_and_drops_lags() {
        let out = gfi_to_single(sample_gfi().lazy(), true).unwrap();
        assert_eq!(out.height(), 2);
        let names: Vec<_> = out
            .get_column_names()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(!names.iter().any(|n| n == "PrevYR"));
        assert!(!names.iter().any(|n| n == "Status"));
        assert_eq!(
            names,
            vec![
                "PlotID",
                "Latitude",
                "Longitude",
                "PA",
                "TreeID",
                "Species",
                "DBH",
                "YR",
                "PlotYR",
            ]
        );
    }

    #[test]
    fn gfi_single_includes_expan_when_present() {
        use crate::schema::{with_expan, ExpanSpec};
        let df = with_expan(sample_gfi(), ExpanSpec::FixedArea).unwrap();
        let out = gfi_to_single(df.lazy(), true).unwrap();
        let names: Vec<_> = out
            .get_column_names()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(names.iter().any(|n| n == "EXPAN"));
        let expan = out.column("EXPAN").unwrap().f64().unwrap();
        assert!((expan.get(0).unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn gfi_single_keeps_extras_but_strips_pairing_columns() {
        let mut df = sample_gfi();
        df.with_column(Series::new("raw_plot_code".into(), &["a", "a", "b"]))
            .unwrap();
        df.with_column(Series::new("notes".into(), &["x", "y", "z"]))
            .unwrap();
        let out = gfi_to_single(df.lazy(), true).unwrap();
        let names: Vec<_> = out
            .get_column_names()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(!names.iter().any(|n| n == "Status"));
        assert!(!names.iter().any(|n| n == "PrevYR"));
        assert!(names.iter().any(|n| n == "raw_plot_code"));
        assert!(names.iter().any(|n| n == "Note"));
        assert!(!names.iter().any(|n| n == "notes"));
    }
}
