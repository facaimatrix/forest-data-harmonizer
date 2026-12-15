use polars::prelude::*;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::mapping::ColumnMapping;
use crate::mapping::CensusType;
use crate::schema::gfi_field_defs;

#[derive(Debug, Error)]
pub enum TransformError {
    #[error("Polars error during transform: {0}")]
    Polars(#[from] PolarsError),
    #[error("wide-to-long pivot failed: {0}")]
    Pivot(String),
    #[error("deduplication failed: no sort key columns found")]
    MissingSortKey,
    #[error("{0}")]
    Msg(String),
}

/// Deduplicate by (PlotID, TreeID, YR), keeping the first occurrence after
/// sorting by (PlotID, TreeID, YR).  Must be called before any lag computation.
pub fn dedup(lf: LazyFrame) -> LazyFrame {
    lf.sort(
        ["PlotID", "TreeID", "YR"],
        SortMultipleOptions::default().with_order_descending_multi([false, false, false]),
    )
    .unique_stable(
        Some(vec!["PlotID".into(), "TreeID".into(), "YR".into()]),
        UniqueKeepStrategy::First,
    )
}

/// Compute the PrevYR column as the lag-1 YR per (PlotID, TreeID).
///
/// Requires the data to already be sorted by (PlotID, TreeID, YR) and
/// deduplicated.
pub fn compute_prev_yr(lf: LazyFrame) -> LazyFrame {
    lf.with_columns([col("YR")
        .shift(lit(1))
        .over([col("PlotID"), col("TreeID")])
        .alias("PrevYR")])
}

/// Compute the PrevDBH column as the lag-1 DBH per (PlotID, TreeID).
pub fn compute_prev_dbh(lf: LazyFrame) -> LazyFrame {
    lf.with_columns([col("DBH")
        .shift(lit(1))
        .over([col("PlotID"), col("TreeID")])
        .alias("PrevDBH")])
}

/// Tokens treated as missing when casting numeric GFI columns.
const NULL_TOKENS: &[&str] = &[
    "", "na", "n/a", "nan", "null", "none", "nil", "nd", ".", "na.",
];

fn has_col(df: &DataFrame, name: &str) -> bool {
    df.get_column_names().iter().any(|n| n.as_str() == name)
}

fn strip_field(name: &str) -> Expr {
    col(name)
        .cast(DataType::String)
        .str()
        .strip_chars(lit(" \t\"'\u{feff}"))
}

fn numeric_or_null(name: &str, dtype: DataType) -> Expr {
    let cleaned = strip_field(name).str().to_lowercase();
    let mut is_null = col(name).is_null().or(cleaned.clone().eq(lit("")));
    for tok in NULL_TOKENS {
        if tok.is_empty() {
            continue;
        }
        is_null = is_null.or(cleaned.clone().eq(lit(*tok)));
    }
    when(is_null)
        .then(lit(NULL).cast(dtype.clone()))
        .otherwise(strip_field(name).cast(dtype))
        .alias(name)
}

/// Cast mapped GFI columns to wire types and turn NA-like tokens into null.
pub fn cast_gfi_types(mut lf: LazyFrame) -> LazyFrame {
    let Ok(schema) = lf.collect_schema() else {
        return lf;
    };
    let mut exprs: Vec<Expr> = Vec::new();
    for (name, dtype) in [
        ("DBH", DataType::Float64),
        ("PrevDBH", DataType::Float64),
        ("PA", DataType::Float64),
        ("EXPAN", DataType::Float64),
        ("Latitude", DataType::Float64),
        ("Longitude", DataType::Float64),
        ("YR", DataType::UInt32),
        ("PrevYR", DataType::UInt32),
    ] {
        if schema.get(name).is_some() {
            exprs.push(numeric_or_null(name, dtype));
        }
    }
    for name in ["PlotID", "TreeID", "Species", "in_dsn", "Status", "PlotYR"] {
        if schema.get(name).is_some() {
            exprs.push(strip_field(name).alias(name));
        }
    }
    if exprs.is_empty() {
        lf
    } else {
        lf.with_columns(exprs)
    }
}

fn prev_yr_is_usable(df: &DataFrame) -> bool {
    if !has_col(df, "PrevYR") {
        return false;
    }
    let Ok(col) = df.column("PrevYR") else {
        return false;
    };
    col.len() > 0 && col.null_count() * 2 < col.len()
}

/// True when TreeID looks like a row id / fill-down, not a persistent stem id,
/// AND the table already carries PrevYR pairing we can use to relink.
pub fn tree_ids_need_relink(df: &DataFrame) -> PolarsResult<bool> {
    if !has_col(df, "PlotID") || !has_col(df, "TreeID") || !has_col(df, "YR") {
        return Ok(false);
    }
    if !prev_yr_is_usable(df) {
        return Ok(false);
    }
    let n_years = df.column("YR")?.n_unique()?;
    if n_years <= 1 {
        return Ok(false);
    }
    let grouped = df
        .clone()
        .lazy()
        .group_by([col("PlotID"), col("TreeID")])
        .agg([len().alias("n")])
        .collect()?;
    let n_trees = grouped.height();
    if n_trees == 0 {
        return Ok(false);
    }
    let n_series = grouped.column("n")?.cast(&DataType::UInt64)?;
    let max_n = n_series.u64()?.max().unwrap_or(0);
    let single = grouped
        .clone()
        .lazy()
        .filter(col("n").cast(DataType::UInt64).eq(lit(1u64)))
        .collect()?
        .height();
    // Fill-down / reused ID: more rows than there are census years.
    if max_n > n_years as u64 {
        return Ok(true);
    }
    // ≥50% of TreeIDs appear in only one census despite populated PrevYR.
    Ok(single * 2 >= n_trees)
}

fn any_i64(v: AnyValue<'_>) -> Option<i64> {
    match v {
        AnyValue::Null => None,
        AnyValue::Int64(x) => Some(x),
        AnyValue::Int32(x) => Some(i64::from(x)),
        AnyValue::Int16(x) => Some(i64::from(x)),
        AnyValue::Int8(x) => Some(i64::from(x)),
        AnyValue::UInt64(x) => i64::try_from(x).ok(),
        AnyValue::UInt32(x) => Some(i64::from(x)),
        AnyValue::UInt16(x) => Some(i64::from(x)),
        AnyValue::UInt8(x) => Some(i64::from(x)),
        AnyValue::Float64(x) if x.is_finite() => Some(x as i64),
        AnyValue::Float32(x) if x.is_finite() => Some(i64::from(x as i32)),
        AnyValue::String(s) => s.trim().trim_matches('"').parse().ok(),
        AnyValue::StringOwned(s) => s.trim().trim_matches('"').parse().ok(),
        other => other.str_value().trim().trim_matches('"').parse().ok(),
    }
}

fn any_f64(v: AnyValue<'_>) -> Option<f64> {
    match v {
        AnyValue::Null => None,
        AnyValue::Float64(x) if x.is_finite() => Some(x),
        AnyValue::Float32(x) if x.is_finite() => Some(f64::from(x)),
        AnyValue::Int64(x) => Some(x as f64),
        AnyValue::Int32(x) => Some(f64::from(x)),
        AnyValue::UInt32(x) => Some(f64::from(x)),
        AnyValue::String(s) => s.trim().trim_matches('"').parse().ok(),
        AnyValue::StringOwned(s) => s.trim().trim_matches('"').parse().ok(),
        other => other.str_value().trim().trim_matches('"').parse().ok(),
    }
}

fn any_str(v: AnyValue<'_>) -> Option<String> {
    match v {
        AnyValue::Null => None,
        AnyValue::String(s) => Some(s.to_string()),
        AnyValue::StringOwned(s) => Some(s.to_string()),
        other => {
            let s = other.str_value().into_owned();
            if s == "null" {
                None
            } else {
                Some(s.trim_matches('"').to_string())
            }
        }
    }
}

/// Rebuild persistent TreeIDs by walking original row order within each plot
/// and chaining rows whose PrevYR/PrevDBH continue the previous measurement.
///
/// This recovers stem identity when the source TreeID is a row counter or was
/// fill-down-copied (a common GFI-template mistake) but PrevYR/PrevDBH are
/// already paired-census values.
pub fn relink_tree_ids_from_pairs(df: DataFrame) -> PolarsResult<DataFrame> {
    let n = df.height();
    if n == 0 {
        return Ok(df);
    }
    let mut df = if has_col(&df, "_src_row") {
        df
    } else {
        df.with_row_index("_src_row".into(), None)?
    };
    df = df.sort(
        ["PlotID", "_src_row"],
        SortMultipleOptions::default().with_order_descending_multi([false, false]),
    )?;

    let plot_col = df.column("PlotID")?;
    let yr_col = df.column("YR")?;
    let prevyr_col = df.column("PrevYR")?;
    let dbh_col = df.column("DBH").ok();
    let prevdbh_col = df.column("PrevDBH").ok();

    let mut new_ids: Vec<String> = Vec::with_capacity(n);
    let mut seq: u32 = 0;
    let mut prev_plot: Option<String> = None;
    let mut prev_yr: Option<i64> = None;
    let mut prev_dbh: Option<f64> = None;

    for i in 0..n {
        let plot = any_str(plot_col.get(i).unwrap_or(AnyValue::Null));
        let yr = any_i64(yr_col.get(i).unwrap_or(AnyValue::Null));
        let prevyr = any_i64(prevyr_col.get(i).unwrap_or(AnyValue::Null));
        let dbh = dbh_col
            .as_ref()
            .and_then(|c| any_f64(c.get(i).unwrap_or(AnyValue::Null)));
        let prevdbh = prevdbh_col
            .as_ref()
            .and_then(|c| any_f64(c.get(i).unwrap_or(AnyValue::Null)));

        let continues = match (prev_plot.as_deref(), plot.as_deref(), prev_yr, prevyr) {
            (Some(pp), Some(cp), Some(ly), Some(py)) if pp == cp && ly == py => match (prev_dbh, prevdbh)
            {
                (Some(a), Some(b)) => (a - b).abs() < 1e-6,
                _ => true,
            },
            _ => false,
        };
        if !continues {
            seq += 1;
        }
        new_ids.push(seq.to_string());
        prev_plot = plot;
        prev_yr = yr;
        prev_dbh = dbh;
    }

    df.with_column(Column::from(Series::new("TreeID".into(), new_ids)))?;
    Ok(df)
}

/// Sort, deduplicate, and (for multi-census) compute PrevYR + PrevDBH after field mapping.
///
/// If the source already has a populated PrevYR column (already-paired GFI
/// template), those values are kept. Recomputing lag from TreeID would destroy
/// pairing when TreeIDs are row-level rather than persistent.
///
/// When TreeIDs are not persistent but PrevYR/PrevDBH are, stem IDs are rebuilt
/// from the measurement chain before dedup so fill-down IDs are not collapsed.
pub fn prepare_mapped_frame(
    lf: LazyFrame,
    census_type: CensusType,
) -> Result<LazyFrame, TransformError> {
    let lf = lf.with_row_index("_src_row", None);
    let lf = cast_gfi_types(lf);
    let mut df = lf.collect()?;

    if tree_ids_need_relink(&df)? {
        let relinked = relink_tree_ids_from_pairs(df.clone())?;
        let n_new = relinked
            .clone()
            .lazy()
            .select([col("PlotID"), col("TreeID")])
            .unique(None, UniqueKeepStrategy::First)
            .collect()?
            .height();
        // Keep the relink only when it actually groups measurements (mean ≥ 2).
        if n_new > 0 && relinked.height() >= n_new.saturating_mul(2) {
            df = relinked;
        }
    }
    if has_col(&df, "_src_row") {
        df = df.drop_many(["_src_row"]);
    }

    let keep_source_prev = census_type == CensusType::Multi && prev_yr_is_usable(&df);

    let lf = df.lazy().sort(
        ["PlotID", "TreeID", "YR"],
        SortMultipleOptions::default().with_order_descending_multi([false, false, false]),
    );
    let lf = dedup(lf);
    let lf = match census_type {
        CensusType::Multi if !keep_source_prev => compute_prev_dbh(compute_prev_yr(lf)),
        _ => lf,
    };
    Ok(lf)
}

/// Melt a wide-format dataset into long format.
///
/// `id_columns`: columns shared across all censuses (e.g. PlotID, TreeID, Status, Species,
///   in_dsn). These are kept on every output row.
/// `dbh_pairs`: `(source_column_name, census_year)` — each DBH column paired with its year.
///
/// Produces a long-format `DataFrame` with `id_columns` + `DBH` (f64) + `YR` (i32).
/// The caller is responsible for calling `sort_for_lag`, `dedup`, and `compute_prev_yr`
/// after this function.
pub fn melt_wide_to_long(
    df: &DataFrame,
    id_columns: &[&str],
    dbh_pairs: &[(&str, u32)],
) -> Result<DataFrame, TransformError> {
    if dbh_pairs.is_empty() {
        return Err(TransformError::Pivot("no DBH column pairs provided".into()));
    }

    let frames: Vec<DataFrame> = dbh_pairs
        .iter()
        .map(|(col_name, year)| {
            let mut exprs: Vec<Expr> = id_columns.iter().map(|c| col(*c)).collect();
            exprs.push(col(*col_name).cast(DataType::Float64).alias("DBH"));
            exprs.push(lit(*year as i32).alias("YR"));
            df.clone()
                .lazy()
                .select(exprs)
                .collect()
                .map_err(TransformError::Polars)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut result = frames[0].clone();
    for frame in &frames[1..] {
        result = result.vstack(frame).map_err(TransformError::Polars)?;
    }
    Ok(result)
}

/// Apply a dataset-specific status remap using a mapping table.
///
/// `remap`: pairs of (source_value, target_code).  Values not in the remap
/// are left unchanged (they will be caught by validation and recoded to "9"
/// if still unknown after this step).
pub fn apply_status_remap(lf: LazyFrame, remap: &[(String, String)]) -> LazyFrame {
    if remap.is_empty() {
        return lf;
    }
    // Build a chained when/then expression.
    let mut expr = col("Status");
    for (src, tgt) in remap {
        expr = when(col("Status").eq(lit(src.clone())))
            .then(lit(tgt.clone()))
            .otherwise(expr);
    }
    lf.with_columns([expr.alias("Status")])
}

/// Rename source columns to their canonical GFI names and add an `in_dsn`
/// literal column.  Columns not present in `mappings` are kept unchanged
/// (they will be non-GFI extras; cast to String when binding multiple files).
///
/// Must be called before any validation or transform that expects GFI column
/// names.
pub fn apply_column_mapping(
    lf: LazyFrame,
    mappings: &[ColumnMapping],
    gfi_dsn: &str,
) -> LazyFrame {
    let field_defs = gfi_field_defs();

    let old_names: Vec<String> = mappings.iter().map(|m| m.source_column.clone()).collect();
    let new_names: Vec<String> = mappings
        .iter()
        .map(|m| {
            field_defs
                .iter()
                .find(|d| d.field == m.target_field)
                .map(|d| d.column_name.to_string())
                .unwrap_or_else(|| m.source_column.clone())
        })
        .collect();

    // `strict = false` so columns absent from the frame are silently skipped.
    lf.rename(old_names, new_names, false)
        .with_columns([lit(gfi_dsn.to_string()).alias("in_dsn")])
}

/// Scale DBH from mm to cm (divide by 10).  Only call when the source unit
/// is confirmed as mm by the contributor in step 1.
pub fn scale_dbh_mm_to_cm(lf: LazyFrame) -> LazyFrame {
    lf.with_columns([(col("DBH") / lit(10.0f64)).alias("DBH")])
}

// ── Status derivation ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct DeriveStatusSummary {
    pub first_census_count: usize,
    pub recruit_count: usize,
    pub subsequent_alive_count: usize,
    pub dead_count: usize,
    pub missing_count: usize,
    pub disappeared_tree_count: usize,
}

/// Derives the Status column from tree/census structure.
///
/// Rules (CLAUDE.md):
/// - Trees whose first appearance is the global min YR → Status "0" (alive anchor)
/// - Trees first appearing in a later census → Status "2" (recruit)
/// - All subsequent censuses for any tree → Status "0" (alive)
///
/// `disappeared_treatment`: if `Some("1")` or `Some("9")`, synthetic rows are
/// appended for trees absent from the latest (global max) census year.
pub fn derive_status_column(
    lf: LazyFrame,
    disappeared_treatment: Option<&str>,
) -> Result<(DataFrame, DeriveStatusSummary), PolarsError> {
    // ── Normalise DBH ─────────────────────────────────────────────────────────
    // Many datasets store missing values as empty cells (read as "") rather than
    // explicit null. Coerce DBH to Float64, treating "", "na", "n/a", "nan",
    // "null", "nd", and "." as null so they correctly signal dead/missing trees.
    let dbh_str = col("DBH").cast(DataType::String).str().to_lowercase();
    let lf = lf.with_columns([
        when(
            col("DBH").is_null()
                .or(dbh_str.clone().eq(lit("")))
                .or(dbh_str.clone().eq(lit("na")))
                .or(dbh_str.clone().eq(lit("n/a")))
                .or(dbh_str.clone().eq(lit("nan")))
                .or(dbh_str.clone().eq(lit("null")))
                .or(dbh_str.clone().eq(lit("nd")))
                .or(dbh_str.eq(lit(".")))
        )
        .then(lit(LiteralValue::Null))
        .otherwise(col("DBH").cast(DataType::Float64))
        .alias("DBH"),
    ]);

    let lf = lf.sort(
        ["PlotID", "TreeID", "YR"],
        SortMultipleOptions::default().with_order_descending_multi([false, false, false]),
    );

    // Global min / max YR
    let yr_stats = lf.clone()
        .select([
            col("YR").cast(DataType::Int64).min().alias("mn"),
            col("YR").cast(DataType::Int64).max().alias("mx"),
        ])
        .collect()?;
    let _global_min_yr = yr_stats.column("mn")?.i64()?.get(0).unwrap_or(0);
    let global_max_yr = yr_stats.column("mx")?.i64()?.get(0).unwrap_or(0);

    // Per-tree and per-plot window columns:
    //   _tmn                 = first census year this tree appears (any DBH, incl. nulls)
    //   _tmx                 = last census year this tree appears (any DBH)
    //   _plot_first_yr       = first census year of the plot — used for recruit detection
    //                          (different plots may start in different years)
    //   _tree_first_valid_yr = first census year this tree has a non-null DBH
    //                          (used for recruit check — avoids counting null rows from
    //                           wide-format melt as the tree's "first appearance")
    //   _last_valid_yr       = last census year this tree has a non-null DBH
    let lf = lf.with_columns([
        col("YR").cast(DataType::Int64)
            .min().over([col("PlotID"), col("TreeID")])
            .alias("_tmn"),
        col("YR").cast(DataType::Int64)
            .max().over([col("PlotID"), col("TreeID")])
            .alias("_tmx"),
        // Per-PLOT first census year (not global) — recruit = tree first appears after this
        col("YR").cast(DataType::Int64)
            .min().over([col("PlotID")])
            .alias("_plot_first_yr"),
        // First census year this tree has a valid (non-null) DBH — used for recruit detection
        col("YR").cast(DataType::Int64)
            .filter(col("DBH").is_not_null())
            .min()
            .over([col("PlotID"), col("TreeID")])
            .alias("_tree_first_valid_yr"),
        // Last census year this tree had a valid (non-null) DBH
        col("YR").cast(DataType::Int64)
            .filter(col("DBH").is_not_null())
            .max()
            .over([col("PlotID"), col("TreeID")])
            .alias("_last_valid_yr"),
    ]);

    // Status derivation (priority order):
    //   "2"  recruit — first row with valid DBH for this tree, and the plot was already
    //                  censused before (handles empty-cell datasets from wide-format melt)
    //   "1"  dead    — DBH null AND last valid DBH was in a strictly earlier census
    //   "9"  missing — DBH null AND will reappear with valid DBH, OR never had valid DBH
    //   "0"  alive   — DBH present, not a recruit row
    let lf = lf.with_columns([
        when(
            // Recruit: this is the tree's first census with a measured DBH, AND the plot
            // had already been censused before this tree's first valid measurement.
            col("YR").cast(DataType::Int64).eq(col("_tree_first_valid_yr"))
                .and(col("_tree_first_valid_yr").gt(col("_plot_first_yr")))
        ).then(lit("2"))
        .when(
            // Dead: DBH null AND no future valid DBH for this tree
            col("DBH").is_null()
                .and(col("_last_valid_yr").is_not_null())
                .and(col("YR").cast(DataType::Int64).gt(col("_last_valid_yr")))
        ).then(lit("1"))
        .when(col("DBH").is_null())
        // Missing: DBH null but tree had / will have a valid DBH (gap), or no valid DBH ever
        .then(lit("9"))
        .otherwise(lit("0"))
        .alias("Status"),
    ]);

    let df = lf.collect()?;

    // Summary counts
    let count_status = |s: &str| -> Result<usize, PolarsError> {
        Ok(df.clone().lazy().filter(col("Status").eq(lit(s))).collect()?.height())
    };
    let recruit_count  = count_status("2")?;
    let dead_count     = count_status("1")?;
    let missing_count  = count_status("9")?;
    // "First-census rows" = rows in their plot's own first census (alive anchors, Status 0)
    let first_census_count = df.clone().lazy()
        .filter(col("YR").cast(DataType::Int64).eq(col("_plot_first_yr")))
        .collect()?.height();
    let subsequent_alive_count = df.height()
        .saturating_sub(first_census_count + recruit_count + dead_count + missing_count);

    // Trees whose last row (any DBH) is before the global last census — truly absent from end
    let disappeared_tree_count = df.clone().lazy()
        .filter(col("_tmx").lt(lit(global_max_yr)))
        .select([col("PlotID"), col("TreeID")])
        .unique(None, UniqueKeepStrategy::First)
        .collect()?.height();

    let df = df.drop_many(["_tmn", "_tmx", "_plot_first_yr", "_tree_first_valid_yr", "_last_valid_yr"]);

    let df = match disappeared_treatment {
        Some(t) if disappeared_tree_count > 0 => add_disappeared_rows(df, global_max_yr, t)?,
        _ => df,
    };

    Ok((df, DeriveStatusSummary {
        first_census_count,
        recruit_count,
        subsequent_alive_count,
        dead_count,
        missing_count,
        disappeared_tree_count,
    }))
}

fn add_disappeared_rows(df: DataFrame, global_max_yr: i64, treatment: &str) -> Result<DataFrame, PolarsError> {
    let yr_dtype = df.column("YR")?.dtype().clone();

    // Last-known row for each tree absent from the final census
    let last_rows = df.clone().lazy()
        .with_columns([
            col("YR").cast(DataType::Int64)
                .max().over([col("PlotID"), col("TreeID")])
                .alias("_mx"),
        ])
        .filter(
            col("_mx").lt(lit(global_max_yr))
                .and(col("YR").cast(DataType::Int64).eq(col("_mx"))),
        )
        .drop(["_mx"])
        .collect()?;

    let n = last_rows.height();
    if n == 0 {
        return Ok(df);
    }

    let mut synthetic = last_rows;

    let new_yr = Series::new("YR".into(), vec![global_max_yr as u32; n]).cast(&yr_dtype)?;
    synthetic.replace("YR", new_yr)?;

    let new_status = Series::new("Status".into(), vec![treatment; n]);
    synthetic.replace("Status", new_status)?;

    let col_names: Vec<String> = synthetic.get_column_names().iter().map(|s| s.to_string()).collect();

    if col_names.contains(&"DBH".to_string()) {
        let null_dbh = Series::new("DBH".into(), vec![Option::<f64>::None; n]);
        synthetic.replace("DBH", null_dbh)?;
    }

    if col_names.contains(&"PrevYR".to_string()) {
        let prevyr_dtype = df.column("PrevYR")?.dtype().clone();
        let null_prevyr = Series::new("PrevYR".into(), vec![Option::<u32>::None; n]).cast(&prevyr_dtype)?;
        synthetic.replace("PrevYR", null_prevyr)?;
    }

    df.vstack(&synthetic)
}

// ── Extended field expressions (field wizard) ─────────────────────────────────

/// Pull a 4-digit year out of a date, a year, or a label that contains a year.
fn year_from_expr(source: Expr) -> Expr {
    let as_str = source.clone().cast(DataType::String);
    let extracted = as_str.str().extract(lit(r"(\d{4})"), 1);
    when(extracted.clone().is_not_null())
        .then(extracted.cast(DataType::UInt32))
        .otherwise(source.cast(DataType::UInt32))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupValueCast {
    /// Plot area, coordinates, and other numeric attributes.
    Float,
    /// Measurement year: 4-digit year, or a date/label that contains one.
    Year,
}

/// Left-join a lookup table onto `lf`.
///
/// Keys are compared as trimmed text, so a numeric code `1` matches `"1"`.
/// Duplicate lookup keys keep the first row, so the join does not multiply
/// census rows. For [`LookupValueCast::Year`], a total miss (every row null)
/// is an error — the key columns do not line up.
pub fn join_lookup(
    mut lf: LazyFrame,
    lookup: DataFrame,
    main_key: &str,
    lookup_key: &str,
    value_col: &str,
    target_col: &str,
    value_cast: LookupValueCast,
) -> Result<LazyFrame, TransformError> {
    let main_schema = lf.collect_schema().map_err(TransformError::Polars)?;
    if main_schema.get(main_key).is_none() {
        return Err(TransformError::Msg(format!(
            "column '{main_key}' not found in the census table (join key for {target_col})"
        )));
    }
    let lk_names: Vec<String> = lookup
        .get_column_names()
        .iter()
        .map(|s| s.to_string())
        .collect();
    if !lk_names.iter().any(|n| n == lookup_key) {
        return Err(TransformError::Msg(format!(
            "column '{lookup_key}' not found in the lookup table (join key for {target_col})"
        )));
    }
    if !lk_names.iter().any(|n| n == value_col) {
        return Err(TransformError::Msg(format!(
            "column '{value_col}' not found in the lookup table (value for {target_col})"
        )));
    }

    let value_expr = match value_cast {
        LookupValueCast::Float => col(value_col).cast(DataType::Float64),
        LookupValueCast::Year => year_from_expr(col(value_col)),
    };
    let key_expr = |name: &str| {
        col(name)
            .cast(DataType::String)
            .str()
            .strip_chars(lit(" \t"))
    };

    // Prepare both sides, then join eagerly. A lazy join in polars 0.46
    // fails to resolve the right-hand key ("column not found") even when
    // that column is on the frame.
    let prepared = lookup
        .lazy()
        .with_columns([
            key_expr(lookup_key).alias("gfilkkey"),
            value_expr.alias("gfilkval"),
        ])
        .unique_stable(
            Some(vec!["gfilkkey".into()]),
            UniqueKeepStrategy::First,
        )
        .select([col("gfilkkey"), col("gfilkval")])
        .collect()
        .map_err(TransformError::Polars)?;

    let mut main = lf
        .with_columns([key_expr(main_key).alias("gfimainkey")])
        .collect()
        .map_err(TransformError::Polars)?;
    if target_col != main_key && main.column(target_col).is_ok() {
        main = main.drop(target_col).map_err(TransformError::Polars)?;
    }

    let mut joined_df = DataFrameJoinOps::join(
        &main,
        &prepared,
        ["gfimainkey"],
        ["gfilkkey"],
        JoinArgs::new(JoinType::Left),
        None,
    )
    .map_err(TransformError::Polars)?;
    joined_df
        .rename("gfilkval", target_col.into())
        .map_err(TransformError::Polars)?;
    for tmp in ["gfimainkey", "gfilkkey"] {
        if joined_df.column(tmp).is_ok() {
            joined_df = joined_df.drop(tmp).map_err(TransformError::Polars)?;
        }
    }

    if value_cast == LookupValueCast::Year {
        let n_rows = joined_df.height();
        let n_null = joined_df
            .column(target_col)
            .map_err(TransformError::Polars)?
            .null_count();
        if n_rows > 0 && n_null == n_rows {
            return Err(TransformError::Msg(format!(
                "lookup for {target_col} matched no rows. Keys are compared as text — check that '{main_key}' and '{lookup_key}' use the same codes, and that '{value_col}' contains a 4-digit year or a date."
            )));
        }
    }

    Ok(joined_df.lazy())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FieldExpr {
    Column  { source: String, target_col: String },
    /// Map a source column to YR, extracting a 4-digit year from dates or integers.
    YearFromColumn { source: String, target_col: String },
    Literal { value: String,  target_col: String },
    Concat  { sources: Vec<String>, sep: String, target_col: String, to_lower: bool, prefix: Option<String> },
}

/// Apply the field wizard's field expressions to the raw DataFrame.
/// Each expr produces one GFI-named column; columns not covered by any expr
/// are left as-is (extra/non-GFI columns are harmless at this stage).
///
/// Returns an error if a required source column is missing or a Concat would
/// produce no columns (avoids a cryptic later failure in `prepare_mapped_frame`).
pub fn apply_field_exprs(
    lf: LazyFrame,
    exprs: &[FieldExpr],
    gfi_dsn: &str,
) -> Result<LazyFrame, TransformError> {
    let mut lf = lf.with_columns([lit(gfi_dsn).alias("in_dsn")]);

    for expr in exprs {
        lf = match expr {
            FieldExpr::Column { source, target_col } => {
                if source == target_col {
                    // Already canonical — verify it exists.
                    let schema = lf
                        .collect_schema()
                        .map_err(|e| TransformError::Polars(e))?;
                    if schema.get(source).is_none() {
                        return Err(TransformError::Msg(format!(
                            "column '{source}' not found in the data (needed for {target_col})"
                        )));
                    }
                    lf
                } else {
                    // Prefer alias over rename: rename(..., strict=false) silently
                    // no-ops when the source name is wrong, which later fails as
                    // "PlotID not found" at sort time.
                    let schema = lf
                        .collect_schema()
                        .map_err(|e| TransformError::Polars(e))?;
                    if schema.get(source).is_none() {
                        return Err(TransformError::Msg(format!(
                            "column '{source}' not found in the data (needed for {target_col})"
                        )));
                    }
                    lf.with_columns([col(source.as_str()).alias(target_col.as_str())])
                }
            }
            FieldExpr::YearFromColumn { source, target_col } => {
                let schema = lf
                    .collect_schema()
                    .map_err(|e| TransformError::Polars(e))?;
                if schema.get(source).is_none() {
                    return Err(TransformError::Msg(format!(
                        "column '{source}' not found in the data (needed for {target_col})"
                    )));
                }
                lf.with_columns([year_from_expr(col(source.as_str())).alias(target_col.as_str())])
            }
            FieldExpr::Literal { value, target_col } => {
                // Parse as f64 for numeric GFI fields (Latitude, Longitude, PA)
                if let Ok(f) = value.parse::<f64>() {
                    lf.with_columns([lit(f).alias(target_col.as_str())])
                } else {
                    lf.with_columns([lit(value.clone()).alias(target_col.as_str())])
                }
            }
            FieldExpr::Concat { sources, sep, target_col, to_lower, prefix } => {
                let schema = lf
                    .collect_schema()
                    .map_err(|e| TransformError::Polars(e))?;
                // Keep sources that exist. Drop a self-named source only when
                // that name is not already a physical column.
                let mut resolved: Vec<&str> = Vec::new();
                for s in sources {
                    let name = s.as_str();
                    if schema.get(name).is_some() {
                        resolved.push(name);
                    } else if name == target_col.as_str() {
                        // Self-ref before the column exists — skip.
                        continue;
                    } else {
                        return Err(TransformError::Msg(format!(
                            "column '{name}' not found in the data (needed to build {target_col})"
                        )));
                    }
                }
                let mut col_exprs: Vec<Expr> = Vec::new();
                if let Some(pfx) = prefix {
                    if !pfx.is_empty() {
                        col_exprs.push(lit(pfx.clone()).cast(DataType::String));
                    }
                }
                col_exprs.extend(resolved.iter().map(|s| col(*s).cast(DataType::String)));
                if col_exprs.is_empty() {
                    return Err(TransformError::Msg(format!(
                        "cannot build {target_col}: no source columns or prefix provided"
                    )));
                }
                let concat_expr = polars::prelude::concat_str(col_exprs, sep.as_str(), true);
                let concat_expr = if *to_lower {
                    concat_expr.str().to_lowercase()
                } else {
                    concat_expr
                };
                lf.with_columns([concat_expr.alias(target_col.as_str())])
            }
        };
    }

    // Hard check before sort/lag — much clearer than Polars "PlotID not found".
    let schema = lf
        .collect_schema()
        .map_err(|e| TransformError::Polars(e))?;
    for need in ["PlotID", "TreeID", "YR"] {
        if schema.get(need).is_none() {
            return Err(TransformError::Msg(format!(
                "mapped data is missing required column '{need}'. \
                 Assign a source column for {need} in Field assignment and try again."
            )));
        }
    }
    Ok(lf)
}

#[cfg(test)]
mod plotid_concat_tests {
    use super::*;

    fn tiny_df() -> DataFrame {
        df!(
            "Ecozona" => &["A", "A"],
            "Eco_plot" => &["P1", "P1"],
            "tree_num" => &["1", "2"],
            "YR" => &[2020u32, 2020],
            "DBH" => &[10.0f64, 12.0],
            "Species" => &["sp1", "sp2"],
        )
        .unwrap()
    }

    fn collect_mapped(lf: LazyFrame) -> Result<DataFrame, PolarsError> {
        prepare_mapped_frame(lf, CensusType::Single)
            .map_err(|e| PolarsError::ComputeError(e.to_string().into()))?
            .collect()
    }

    /// Concat PlotID from Eco_plot alone (plus TreeID/YR renames) should succeed.
    #[test]
    fn concat_plotid_from_eco_plot_only_ok() {
        let exprs = vec![
            FieldExpr::Concat {
                sources: vec!["Eco_plot".into()],
                sep: "_".into(),
                target_col: "PlotID".into(),
                to_lower: true,
                prefix: None,
            },
            FieldExpr::Column {
                source: "tree_num".into(),
                target_col: "TreeID".into(),
            },
            FieldExpr::Column {
                source: "YR".into(),
                target_col: "YR".into(),
            },
        ];
        let lf = apply_field_exprs(tiny_df().lazy(), &exprs, "in_test")
            .expect("apply_field_exprs");
        let out = collect_mapped(lf).expect("Eco_plot-only PlotID concat should collect");
        assert!(out.column("PlotID").is_ok());
        assert_eq!(out.column("PlotID").unwrap().str().unwrap().get(0), Some("p1"));
    }

    /// Production bug shape: sources=["Eco_plot","PlotID"] for target PlotID.
    /// Self-ref is stripped so mapping still succeeds from Eco_plot alone.
    #[test]
    fn concat_plotid_strips_self_ref_source() {
        let exprs = vec![
            FieldExpr::Concat {
                sources: vec!["Eco_plot".into(), "PlotID".into()],
                sep: "_".into(),
                target_col: "PlotID".into(),
                to_lower: true,
                prefix: None,
            },
            FieldExpr::Column {
                source: "tree_num".into(),
                target_col: "TreeID".into(),
            },
            FieldExpr::YearFromColumn {
                source: "YR".into(),
                target_col: "YR".into(),
            },
            FieldExpr::Column {
                source: "DBH".into(),
                target_col: "DBH".into(),
            },
            FieldExpr::Column {
                source: "Species".into(),
                target_col: "Species".into(),
            },
        ];
        let lf = apply_field_exprs(tiny_df().lazy(), &exprs, "in_arg_sosa_2026_s")
            .expect("self-ref PlotID source should be stripped");
        let out = collect_mapped(lf).expect("collect after strip");
        assert_eq!(out.column("PlotID").unwrap().str().unwrap().get(0), Some("p1"));
    }

    /// A truly missing non-self source still fails (guard does not hide typos).
    #[test]
    fn concat_plotid_missing_other_source_still_fails() {
        let exprs = vec![
            FieldExpr::Concat {
                sources: vec!["Eco_plot".into(), "NoSuchCol".into()],
                sep: "_".into(),
                target_col: "PlotID".into(),
                to_lower: true,
                prefix: None,
            },
            FieldExpr::Column {
                source: "tree_num".into(),
                target_col: "TreeID".into(),
            },
        ];
        let err = match apply_field_exprs(tiny_df().lazy(), &exprs, "in_test") {
            Ok(_) => panic!("missing source must still fail"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("NoSuchCol") || err.to_string().to_lowercase().contains("not found"),
            "unexpected error: {err}"
        );
    }

    /// Single-source concat must not invent a PlotID self-reference in the plan.
    #[test]
    fn concat_plotid_eco_plot_only_plan_has_no_plotid_source() {
        let exprs = vec![
            FieldExpr::Concat {
                sources: vec!["Eco_plot".into()],
                sep: "_".into(),
                target_col: "PlotID".into(),
                to_lower: true,
                prefix: None,
            },
            FieldExpr::Column {
                source: "tree_num".into(),
                target_col: "TreeID".into(),
            },
            FieldExpr::Column {
                source: "YR".into(),
                target_col: "YR".into(),
            },
        ];
        let lf = apply_field_exprs(tiny_df().lazy(), &exprs, "in_test").expect("apply");
        let plan = format!("{:?}", lf.explain(false).unwrap_or_default());
        assert!(
            !plan.contains("concat_horizontal([col(\"PlotID\")])")
                && !plan.contains("concat_horizontal([col(\"PlotID\")"),
            "single-source PlotID concat must not reference PlotID as a source: {plan}"
        );
        collect_mapped(lf).expect("Eco_plot-only concat should succeed");
    }

    /// Rename Eco_plot→PlotID then Concat TreeID from [PlotID, tree_num].
    /// If Polars reorders rename vs with_columns, this fails with PlotID not found.
    #[test]
    fn rename_plotid_then_treeid_concat_using_plotid() {
        let exprs = vec![
            FieldExpr::Column {
                source: "Eco_plot".into(),
                target_col: "PlotID".into(),
            },
            FieldExpr::Concat {
                sources: vec!["PlotID".into(), "tree_num".into()],
                sep: "_".into(),
                target_col: "TreeID".into(),
                to_lower: true,
                prefix: None,
            },
            FieldExpr::Column {
                source: "YR".into(),
                target_col: "YR".into(),
            },
        ];
        let lf = apply_field_exprs(tiny_df().lazy(), &exprs, "in_test").expect("apply");
        match collect_mapped(lf) {
            Ok(out) => {
                let tree = out.column("TreeID").unwrap().str().unwrap().get(0).unwrap();
                assert_eq!(tree, "p1_1");
            }
            Err(e) => {
                panic!(
                    "rename→TreeID concat failed (possible LazyFrame reorder bug): {e}"
                );
            }
        }
    }

    /// Same dependency via Concat PlotID (not rename) then TreeID concat on PlotID.
    #[test]
    fn concat_plotid_then_treeid_concat_using_plotid() {
        let exprs = vec![
            FieldExpr::Concat {
                sources: vec!["Eco_plot".into()],
                sep: "_".into(),
                target_col: "PlotID".into(),
                to_lower: true,
                prefix: Some("site".into()),
            },
            FieldExpr::Concat {
                sources: vec!["PlotID".into(), "tree_num".into()],
                sep: "_".into(),
                target_col: "TreeID".into(),
                to_lower: true,
                prefix: None,
            },
            FieldExpr::Column {
                source: "YR".into(),
                target_col: "YR".into(),
            },
        ];
        let lf = apply_field_exprs(tiny_df().lazy(), &exprs, "in_test").expect("apply");
        match collect_mapped(lf) {
            Ok(out) => {
                let plot = out.column("PlotID").unwrap().str().unwrap().get(0).unwrap();
                let tree = out.column("TreeID").unwrap().str().unwrap().get(0).unwrap();
                assert_eq!(plot, "site_p1");
                assert_eq!(tree, "site_p1_1");
            }
            Err(e) => {
                panic!(
                    "Concat PlotID→TreeID concat failed (possible with_columns fusion): {e}"
                );
            }
        }
    }
}

#[cfg(test)]
mod paired_template_tests {
    use super::*;

    fn paired_template() -> DataFrame {
        // Already-paired GFI template: TreeID is a row counter (then fill-down
        // 99), but PrevYR/PrevDBH chain the real stems. Two trees × 3 years.
        df!(
            "PlotID" => &["P1", "P1", "P1", "P1", "P1", "P1"],
            "TreeID" => &["1", "2", "3", "99", "99", "99"],
            "YR" => &[1997u32, 1999, 2001, 1997, 1999, 2001],
            "PrevYR" => &[1995u32, 1997, 1999, 1995, 1997, 1999],
            "DBH" => &[10.0f64, 11.0, 12.0, 20.0, 21.0, 22.0],
            "PrevDBH" => &[9.5f64, 10.0, 11.0, 19.0, 20.0, 21.0],
            "Status" => &["0", "0", "0", "0", "0", "0"],
            "Species" => &["sp_a", "sp_a", "sp_a", "sp_b", "sp_b", "sp_b"],
        )
        .unwrap()
    }

    #[test]
    fn keeps_source_prevyr_and_relinks_row_ids() {
        let out = prepare_mapped_frame(paired_template().lazy(), CensusType::Multi)
            .expect("prepare")
            .collect()
            .expect("collect");
        assert_eq!(out.height(), 6, "must not drop paired rows or collapse fill-down IDs");
        let trees = out
            .clone()
            .lazy()
            .select([col("PlotID"), col("TreeID")])
            .unique(None, UniqueKeepStrategy::First)
            .collect()
            .unwrap()
            .height();
        assert_eq!(trees, 2, "two stems after relink");
        let prev = out.column("PrevYR").unwrap();
        let years: Vec<u32> = (0..out.height())
            .filter_map(|i| prev.u32().ok()?.get(i))
            .collect();
        assert!(years.contains(&1995), "source PrevYR=1995 must be kept, got {years:?}");
    }

    #[test]
    fn computes_lag_when_prevyr_absent() {
        let df = df!(
            "PlotID" => &["P1", "P1"],
            "TreeID" => &["T1", "T1"],
            "YR" => &[2010u32, 2015],
            "DBH" => &[10.0f64, 12.0],
        )
        .unwrap();
        let out = prepare_mapped_frame(df.lazy(), CensusType::Multi)
            .expect("prepare")
            .collect()
            .expect("collect");
        let prev = out.column("PrevYR").unwrap();
        assert!(prev.u32().unwrap().get(0).is_none());
        assert_eq!(prev.u32().unwrap().get(1), Some(2010));
    }

    #[test]
    fn cast_treats_na_as_null_dbh() {
        let df = df!(
            "PlotID" => &["P1", "P1"],
            "TreeID" => &["T1", "T2"],
            "YR" => &["2010", "2010"],
            "DBH" => &["12.5", "NA"],
        )
        .unwrap();
        let out = prepare_mapped_frame(df.lazy(), CensusType::Single)
            .expect("prepare")
            .collect()
            .expect("collect");
        let dbh = out.column("DBH").unwrap().f64().unwrap();
        assert_eq!(dbh.get(0), Some(12.5));
        assert_eq!(dbh.get(1), None);
    }

    #[test]
    fn boltz_template_keeps_paired_rows_when_file_present() {
        let path = std::path::Path::new(
            r"e:\GFI\GFI_Data\1_GFI_Ongoing\GFI_BO1\1_Original\FinalBO_Boltz_GFITEMPLATE_AM.csv",
        );
        if !path.exists() {
            return;
        }
        let df = crate::reader::read_file(path).expect("read boltz csv");
        assert!(df.height() > 20_000, "expected full table, got {}", df.height());
        let lf = df.lazy().with_columns([
            col("Status(0/1/2)").alias("Status"),
        ]);
        let out = prepare_mapped_frame(lf, CensusType::Multi)
            .expect("prepare")
            .collect()
            .expect("collect");
        assert!(
            out.height() > 20_000,
            "paired GFI template must not collapse; got {} rows",
            out.height()
        );
        let trees = out
            .clone()
            .lazy()
            .select([col("PlotID"), col("TreeID")])
            .unique(None, UniqueKeepStrategy::First)
            .collect()
            .unwrap()
            .height();
        assert!(
            trees > 5_000 && trees < 10_000,
            "expected ~6600 stems after relink, got {trees}"
        );
        let prev = out.column("PrevYR").unwrap();
        let has_1995 = (0..out.height()).any(|i| {
            prev.u32().ok().and_then(|c| c.get(i)) == Some(1995)
        });
        assert!(has_1995, "1995 PrevYR from source pairing must survive");
    }
}

#[cfg(test)]
mod lookup_year_tests {
    use super::*;

    #[test]
    fn year_lookup_joins_on_text_key_without_duplicating_rows() {
        let main = df!(
            "PlotID" => &["P1", "P1", "P1"],
            "TreeID" => &["T1", "T1", "T2"],
            "Census" => &["A", "B", " A"],
            "DBH" => &[10.0f64, 11.0, 9.0],
        )
        .unwrap();
        // Duplicate key A must not multiply census rows. "2015-06-01" yields 2015.
        let lookup = df!(
            "Code" => &["A", "A", "B"],
            "MeasYear" => &["2010", "1999", "2015-06-01"],
        )
        .unwrap();

        let out = join_lookup(
            main.lazy(),
            lookup,
            "Census",
            "Code",
            "MeasYear",
            "YR",
            LookupValueCast::Year,
        )
        .expect("join")
        .collect()
        .expect("collect");

        assert_eq!(out.height(), 3);
        let yr = out.column("YR").unwrap().u32().unwrap();
        assert_eq!(yr.get(0), Some(2010));
        assert_eq!(yr.get(1), Some(2015));
        assert_eq!(yr.get(2), Some(2010));
    }

    #[test]
    fn year_lookup_matches_numeric_code_to_text_code() {
        let main = df!(
            "Code" => &[1i32, 2],
            "DBH" => &[10.0f64, 12.0],
        )
        .unwrap();
        let lookup = df!(
            "Code" => &["1", "2"],
            "Year" => &[2010u32, 2014],
        )
        .unwrap();
        let out = join_lookup(
            main.lazy(),
            lookup,
            "Code",
            "Code",
            "Year",
            "YR",
            LookupValueCast::Year,
        )
        .expect("join")
        .collect()
        .expect("collect");
        let yr = out.column("YR").unwrap().u32().unwrap();
        assert_eq!(yr.get(0), Some(2010));
        assert_eq!(yr.get(1), Some(2014));
    }

    #[test]
    fn year_lookup_total_miss_is_an_error() {
        let main = df!("Code" => &["Z"], "DBH" => &[1.0f64]).unwrap();
        let lookup = df!("Code" => &["A"], "Year" => &["2010"]).unwrap();
        let err = match join_lookup(
            main.lazy(),
            lookup,
            "Code",
            "Code",
            "Year",
            "YR",
            LookupValueCast::Year,
        ) {
            Ok(_) => panic!("no matching keys must fail"),
            Err(e) => e,
        };
        assert!(
            err.to_string().to_lowercase().contains("matched no rows"),
            "{err}"
        );
    }
}
