use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::lookup::LookupReport;
use crate::mapping::DatasetMetadata;
use crate::i18n::curation_label;
use crate::validation::{Severity, ValidationFinding, ValidationRule};

/// Fixed curation-log template, partially pre-filled from the guided flow.
///
/// Sections that require PI-level judgment are left blank for the curator.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CurationLog {
    pub dataset: Option<String>,
    pub country: Option<String>,
    pub site: Option<String>,
    pub pi: Option<String>,
    pub curator: String,
    pub date_received: Option<String>,
    pub date_processed: Option<String>,
    pub source_format: Vec<String>,
    pub pivot_restructuring: Vec<String>,
    pub duplicate_resolution: Vec<String>,
    pub missing_interpolated: Vec<String>,
    pub species_issues: Vec<String>,
    pub exclusions: Vec<String>,
    pub notes: Vec<String>,
}

impl CurationLog {
    pub fn new(curator: &str) -> Self {
        CurationLog {
            curator: curator.to_string(),
            date_processed: Some(Utc::now().format("%Y-%m-%d").to_string()),
            ..Default::default()
        }
    }

    /// Pre-fill fields that are derivable from the contributor mapping + metadata.
    pub fn prefill_from_metadata(&mut self, meta: &DatasetMetadata, dsn: &str) {
        self.dataset = Some(dsn.to_string());
        self.country = meta.country.clone();
        self.site = meta.site.clone();
        self.pi = meta.pi.clone();
    }

    /// Record integrity-check findings (auto-recode, auto-drop, and escalate).
    pub fn append_validation_findings(&mut self, findings: &[ValidationFinding], locale: &str) {
        for f in findings {
            let line = format_finding_line(locale, f);
            match f.rule {
                ValidationRule::DuplicateTreeWithinPlotYear => {
                    self.duplicate_resolution.push(line);
                }
                ValidationRule::RecruitMissingDbh | ValidationRule::OrphanDeadFirstCensus => {
                    self.exclusions.push(line);
                }
                ValidationRule::AliveMissingDbh
                | ValidationRule::UnknownStatus
                | ValidationRule::DeadTreeHasDbh => {
                    self.missing_interpolated.push(line);
                }
                _ => self.notes.push(line),
            }
        }
    }

    /// Append curation entries from Escalate-severity validation findings.
    pub fn append_escalated_findings(&mut self, findings: &[ValidationFinding]) {
        self.append_validation_findings(
            &findings
                .iter()
                .filter(|f| matches!(f.severity, Severity::Escalate))
                .cloned()
                .collect::<Vec<_>>(),
            "en",
        );
    }

    /// Record rows a lookup table could not fill, so the gap is not silent.
    pub fn append_lookup_report(&mut self, report: &LookupReport) {
        if report.unmatched_rows > 0 {
            self.notes.push(format!(
                "[AUTO-FLAGGED] LookupUnmatched ({} source rows) — no lookup entry for {} = {}",
                report.unmatched_rows,
                report.key_column,
                report.unmatched_keys.join(", ")
            ));
        }
        for (column, rows) in &report.blank_values {
            self.notes.push(format!(
                "[AUTO-FLAGGED] LookupBlank ({rows} source rows) — lookup has no {column} value"
            ));
        }
    }

    /// Render to the fixed plain-text template format.
    pub fn render(&self) -> String {
        self.render_with_locale("en")
    }

    /// Render with localized section headers (en / es / pt).
    pub fn render_with_locale(&self, locale: &str) -> String {
        use crate::i18n::curation_label;

        let mut out = String::new();

        fn opt(v: &Option<String>) -> &str {
            v.as_deref().unwrap_or("")
        }
        fn lines(v: &[String]) -> String {
            if v.is_empty() {
                String::new()
            } else {
                v.iter().map(|s| format!("  {}", s)).collect::<Vec<_>>().join("\n")
            }
        }

        out.push_str(&format!(
            "{} {}\n",
            curation_label(locale, "dataset"),
            opt(&self.dataset)
        ));
        out.push_str(&format!(
            "{} {}\n",
            curation_label(locale, "country"),
            opt(&self.country)
        ));
        out.push_str(&format!("{} {}\n", curation_label(locale, "site"), opt(&self.site)));
        out.push_str(&format!("{} {}\n", curation_label(locale, "pi"), opt(&self.pi)));
        out.push_str(&format!("{} {}\n", curation_label(locale, "curator"), self.curator));
        out.push_str(&format!(
            "{} {}\n",
            curation_label(locale, "date_received"),
            opt(&self.date_received)
        ));
        out.push_str(&format!(
            "{} {}\n",
            curation_label(locale, "date_processed"),
            opt(&self.date_processed)
        ));
        out.push_str(&format!("{}\n", curation_label(locale, "source")));
        out.push_str(&lines(&self.source_format));
        out.push('\n');
        out.push_str(&format!("{}\n", curation_label(locale, "pivot")));
        out.push_str(&lines(&self.pivot_restructuring));
        out.push('\n');
        out.push_str(&format!("{}\n", curation_label(locale, "duplicate")));
        out.push_str(&lines(&self.duplicate_resolution));
        out.push('\n');
        out.push_str(&format!("{}\n", curation_label(locale, "missing")));
        out.push_str(&lines(&self.missing_interpolated));
        out.push('\n');
        out.push_str(&format!("{}\n", curation_label(locale, "species")));
        out.push_str(&lines(&self.species_issues));
        out.push('\n');
        out.push_str(&format!("{}\n", curation_label(locale, "exclusions")));
        out.push_str(&lines(&self.exclusions));
        out.push('\n');
        out.push_str(&format!("{}\n", curation_label(locale, "notes")));
        out.push_str(&lines(&self.notes));
        out.push('\n');

        out
    }
}

fn rule_label_key(rule: ValidationRule) -> &'static str {
    match rule {
        ValidationRule::DuplicateTreeWithinPlotYear => "rule_duplicate",
        ValidationRule::UnknownStatus => "rule_unknown_status",
        ValidationRule::DeadTreeHasDbh => "rule_dead_has_dbh",
        ValidationRule::RecruitMissingDbh => "rule_recruit_missing_dbh",
        ValidationRule::OrphanDeadFirstCensus => "rule_orphan_dead",
        ValidationRule::RecruitAtMinYear => "rule_recruit_min_year",
        ValidationRule::NoPersistentTreeId => "rule_no_persistent_tree_id",
        ValidationRule::AliveMissingDbh => "rule_alive_missing_dbh",
        ValidationRule::PlotAreaLooksLikeM2 => "rule_plot_area_m2",
    }
}

fn format_finding_line(locale: &str, f: &ValidationFinding) -> String {
    let tag = match f.severity {
        Severity::AutoDrop => curation_label(locale, "auto_drop"),
        Severity::AutoRecode => curation_label(locale, "auto_recode"),
        _ => curation_label(locale, "auto_flagged"),
    };
    format!(
        "{} {} ({} {}) — {}",
        tag,
        curation_label(locale, rule_label_key(f.rule)),
        f.row_count,
        curation_label(locale, "rows"),
        f.message
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_contains_curator_header() {
        let log = CurationLog::new("Vandana Shiva");
        let rendered = log.render();
        assert!(rendered.contains("CURATOR: Vandana Shiva"));
        assert!(rendered.contains("--- SOURCE FORMAT ---"));
    }

    #[test]
    fn auto_recode_findings_are_written() {
        let mut log = CurationLog::new("Vandana Shiva");
        log.append_validation_findings(
            &[
                ValidationFinding {
                    rule: ValidationRule::AliveMissingDbh,
                    severity: Severity::AutoRecode,
                    message: "4324 rows recoded".into(),
                    row_count: 4324,
                    action: crate::validation::RecommendedAction::RecodeToDead,
                },
                ValidationFinding {
                    rule: ValidationRule::PlotAreaLooksLikeM2,
                    severity: Severity::AutoRecode,
                    message: "PA converted m2 to ha".into(),
                    row_count: 26464,
                    action: crate::validation::RecommendedAction::ConvertPaToHectares,
                },
            ],
            "en",
        );
        let rendered = log.render();
        assert!(rendered.contains("[AUTO-RECODE] Alive with no DBH (4324 rows)"));
        assert!(rendered.contains("--- MISSING / INTERPOLATED DATA ---"));
        assert!(rendered.contains("4324 rows recoded"));
        assert!(rendered.contains("[AUTO-RECODE] PA looks like m² (26464 rows)"));
        assert!(rendered.contains("PA converted m2 to ha"));
    }
}
