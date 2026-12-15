# GFI Harmonizer — Design

## Purpose
A contributor-facing desktop tool that absorbs the heterogeneity of incoming
forest-inventory data and guides a non-curator through producing a **draft** GFI
paired-census dataset. The authoritative GFI finalization remains a curator
responsibility on the same `gfi-core` engine (separate "curator" build).

## Why this split
- All variation across contributors is on the **input** side (wide vs long,
  idiosyncratic column names, different status vocabularies, different census
  structures, units). The GFI **output** is fixed.
- So the app is fundamentally a **guided schema-mapping + validation tool**. The
  flexibility lives in a per-contributor mapping config the user builds, not in
  hard-coded branching.
- Correctness-critical, judgment-laden steps stay single-sourced in `gfi-core`
  and, where they require PI decisions, are escalated to the log rather than
  resolved by the contributor.

## Input gate: structural contract (require), not semantic schema (don't)
Require up front, because the app genuinely cannot guide around them:
- one rectangular table per dataset
- a single header row
- consistent row grain
- no merged cells, no stacked sub-tables / report-style layout

Do **not** require (these are the app's job, resolved in the flow):
- what columns mean, the status vocabulary, wide-vs-long shape, plot/census
  identity, units.

The gate runs after loading any file and, on failure, returns plain-language
diagnostics ("this sheet has merged cells and looks like two tables — please give
one clean table per dataset"), not a blind precondition.

## Guided prompt sequence
0. **Load file** (XLSX/CSV/PARQUET) → table preview → structural-contract gate.
1. **Dataset-level declarations the table often omits** — plots covered, census
   years, DBH units (cm vs mm), coordinate CRS, country/site. The contributor
   uniquely knows these and they are invisible in the raw numbers.
2. **Column mapping** — source columns → GFI fields, fuzzy auto-suggested from
   headers. Save the mapping keyed to the contributor's `in_dsn` so repeat
   submissions reuse it. Also ask whether plots are **fixed-area** (default Yes):
   if Yes, tree-level `EXPAN` (expansion factor) = `1/PA`; if No, enter a
   constant EXPAN or leave blank ("Add later").
3. **Shape** — detect wide format; offer a pivot/melt wizard if per-census
   year-columns exist ("tell me which columns are per-census DBH; I'll reshape").
4. **Status vocabulary → GFI status** — contributor maps their codes
   (alive/dead/recruit/"chopped down"/n-a) to GFI status, with conservative
   defaults wired in (ambiguous → 9; anthropogenic removal → 1 with note kept).
5. **Validation** — run the integrity checks (see below); show flagged rows in plain
   language for the contributor to resolve or escalate to the log.
6. **Export** — all three formats, `_DRAFT` suffix + embedded provenance, plus a
   metadata sidecar and a curation-log skeleton. Tree tables include `PA` and
   `EXPAN` when available.

## Validation checks (port of report_gfi semantics)
- Duplicate TreeID within Plot + Year (dedup must run before any lag).
- First-census anchor detection (`PrevYR` null AND `Status == "0"`) vs recruits
  (`Status == "2"`, identified by `YR != min(YR)` per tree).
- Dead trees must have `DBH = null`.
- `Status == "2"` with no DBH → drop.
- `PrevYR` null AND `Status == "1"` → drop.
- Lag/previous-value structure correct only after sort by (PlotID, TreeID, YR)
  and group by both PlotID and TreeID.

## Provenance / draft marking
- Filename suffix `_DRAFT` for human legibility.
- Embedded, machine-verifiable provenance inside each file:
  - PARQUET: footer key-value metadata
  - XLSX: a metadata/properties sheet
  - CSV: a leading header comment line
  - Fields: `build=draft`, app_version, schema_version, contributor `gfi_dsn`,
    timestamp.
- Because both apps compile from `gfi-core`, the contributor build is configured
  so it cannot emit an authoritative stamp. (Optional future hardening: curator
  export carries a signature the draft build cannot generate.)

## Curation-log skeleton (fixed template — emit pre-filled where possible)
```
DATASET:
COUNTRY:
SITE:
PI:
CURATOR: Vandana Shiva
DATE RECEIVED:
DATE PROCESSED:
--- SOURCE FORMAT ---
--- PIVOT / RESTRUCTURING ---
--- DUPLICATE RESOLUTION ---
--- MISSING / INTERPOLATED DATA ---
--- SPECIES ISSUES ---
--- EXCLUSIONS ---
--- NOTES ---
```

## Anti-drift principle
`gfi-core` is the single source of truth. The contributor and curator apps are
thin Tauri shells over it; draft-vs-authoritative is a runtime/build flag into the
same export path, never a parallel reimplementation.

## Plot coordinates

Field tables often mix UTM zones and longitude/latitude without saying so. A
wrong reading still produces a number, so later maps and raster joins silently
use another region. `gfi-core::locations` tries, for each record, the declared
CRS, every WGS 84 UTM zone that covers the country's bounding box, and WGS 84
lon/lat when the numbers look like degrees. The first reading that falls inside
the country (or within `tolerance_km`, default 2 km, so mangroves and simplified
coasts still count) is kept. If the declared reading is already inside, it is
never reinterpreted, including eastings that extend one UTM zone across the
whole country.

The contributor app writes the chosen position as WGS 84 decimal degrees into
the selected X/Y columns. When the declared reading was already WGS 84 and
inside, those numbers are copied through unchanged. The first run copies the
original column into `{name}_raw`. Records that are outside in every reading
are flagged `outside_country` and their output X/Y are set to null; the raw
values stay. Records without coordinates are flagged `no_coordinates`.

Other flags, joined with `; `: `ok`, `read_as <CRS>`, `repaired: <kind>` (only
when repairs are enabled; the app leaves them off), `ambiguous`,
`far_from_group`. Ambiguity (two zones both inside a narrow strip) is broken by
the majority CRS of other PlotID rows that have exactly one reading inside.
`far_from_group` marks a row more than 3 km from the median lon/lat of its
PlotID; the coordinates are kept.

The country is the dataset ISO3 from the setup step. A GeoJSON or Shapefile the
user supplies is used as the outline. Otherwise the simplified ADM0 geometry is
downloaded once from geoBoundaries (`gbOpen/{ISO3}/ADM0`, field
`simplifiedGeometryGeoJSON`) and cached. Those outlines are © geoBoundaries
(ODbL). Offline, with nothing cached, the check asks for a file. GeoPackage is
not read directly. A datum shift (NAD27 versus WGS 84, about 100–300 m in
Central America) cannot be detected this way, because both readings fall inside
the country; the datum has to come from metadata. CSV and TSV export write
floats with 15 digits after the decimal so a value that was left unchanged
survives the file.

## Open question
No persistent TreeID across censuses → cannot build paired-census linkage. Decide
flag-and-escalate vs hard stop; this sets the strictness of the input gate.
