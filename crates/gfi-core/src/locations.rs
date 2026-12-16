//! Polyglot coordinate interpreter.
//!
//! Plot tables often mix UTM zones and longitude/latitude without saying so.
//! For each record this module tries the declared CRS, every UTM zone that
//! covers the country, and (when the numbers look like degrees) WGS 84.
//! A reading that already falls inside the country is kept exactly. Anything
//! else is converted to the target CRS, or cleared when no reading is inside.
//!
//! Datum shifts (NAD27 versus WGS 84, about 100–300 m in Central America)
//! cannot be detected this way: both land inside the country. The datum has
//! to come from metadata.
//!
//! Country outlines downloaded from geoBoundaries are © geoBoundaries
//! (ODbL). A file the user supplies is used instead of that download.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use geo::algorithm::closest_point::ClosestPoint;
use geo::{Closest, Contains, HaversineDistance, Intersects, LineString, MultiPolygon, Point, Polygon};
use proj4rs::proj::Proj;
use proj4rs::transform::transform;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct LocationSettings {
    /// CRS the table claims to be in (`EPSG:32616`, `EPSG:4326`, …).
    pub declared_crs: String,
    /// CRS of `x`/`y` on output. The contributor app uses `EPSG:4326`.
    pub target_crs: String,
    /// Points this close to the border or coast, in km, still count as inside.
    pub tolerance_km: f64,
    /// Flag a record farther than this from the median of its group.
    pub group_max_km: f64,
    /// Null output coordinates when every reading is outside the country.
    pub null_outside: bool,
    /// Try swapped axes and a flipped longitude sign after the main readings.
    pub enable_repairs: bool,
    /// Extra CRS codes tried after the generated candidates (national grids).
    pub extra_crs: Vec<String>,
}

impl Default for LocationSettings {
    fn default() -> Self {
        Self {
            declared_crs: "EPSG:4326".into(),
            target_crs: "EPSG:4326".into(),
            tolerance_km: 2.0,
            group_max_km: 3.0,
            null_outside: true,
            enable_repairs: false,
            extra_crs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocationInput {
    pub id: String,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub group_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocationRow {
    pub id: String,
    pub x_raw: Option<f64>,
    pub y_raw: Option<f64>,
    pub crs_read: Option<String>,
    /// Output X in `target_crs`. Null when the record is outside and `null_outside`.
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub lon: Option<f64>,
    pub lat: Option<f64>,
    pub dist_country_km: Option<f64>,
    pub dist_group_km: Option<f64>,
    pub flag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocationReport {
    pub rows: Vec<LocationRow>,
    /// Full flag string → count.
    pub counts: BTreeMap<String, usize>,
    pub n_converted: usize,
    pub n_outside: usize,
    pub warning: String,
}

#[derive(Clone)]
struct Reading {
    crs: String,
    /// `swapped` or `lon_sign` when this is a repair reading.
    repair: Option<&'static str>,
    swap: bool,
    flip_lon: bool,
}

#[derive(Clone)]
struct Scored {
    crs: String,
    repair: Option<&'static str>,
    lon: f64,
    lat: f64,
    dist_km: f64,
    within: bool,
}

/// Interpret every record against `country` (lon/lat, already dissolved).
pub fn interpret(
    records: &[LocationInput],
    country: &MultiPolygon<f64>,
    settings: &LocationSettings,
) -> Result<LocationReport, String> {
    if country.0.is_empty() {
        return Err("country boundary has no polygons".into());
    }
    let candidates = candidate_readings(country, settings)?;
    let scored: Vec<Vec<Scored>> = records
        .iter()
        .map(|rec| score_record(rec, &candidates, country, settings.tolerance_km))
        .collect();

    // First choice before the group vote: declared CRS when it lands inside,
    // otherwise the earliest reading that does.
    let mut chosen_idx: Vec<Option<usize>> = scored
        .iter()
        .map(|list| pick_index(list, &settings.declared_crs))
        .collect();

    let unresolved = resolve_ambiguity(&scored, &mut chosen_idx, records);

    let mut rows: Vec<LocationRow> = records
        .iter()
        .enumerate()
        .map(|(i, rec)| {
            materialise_row(rec, &scored[i], chosen_idx[i], settings, unresolved[i])
        })
        .collect();

    apply_group_distances(&mut rows, records, settings.group_max_km);

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut n_converted = 0;
    let mut n_outside = 0;
    for row in &rows {
        *counts.entry(row.flag.clone()).or_insert(0) += 1;
        if row.flag.split("; ").any(|p| p.starts_with("read_as ") || p.starts_with("repaired:")) {
            n_converted += 1;
        }
        if row.flag.split("; ").any(|p| p == "outside_country") {
            n_outside += 1;
        }
    }
    let warning = if n_converted == 0 && n_outside == 0 {
        String::new()
    } else {
        format!(
            "{n_converted} coordinates were read in a different CRS and converted. \
             {n_outside} are outside the country and were cleared."
        )
    };

    Ok(LocationReport {
        rows,
        counts,
        n_converted,
        n_outside,
        warning,
    })
}

fn pick_index(list: &[Scored], declared: &str) -> Option<usize> {
    let within: Vec<usize> = list
        .iter()
        .enumerate()
        .filter(|(_, s)| s.within)
        .map(|(i, _)| i)
        .collect();
    if within.is_empty() {
        return None;
    }
    if let Some(i) = within.iter().copied().find(|&i| {
        list[i].crs.eq_ignore_ascii_case(declared) && list[i].repair.is_none()
    }) {
        return Some(i);
    }
    Some(within[0])
}

/// `true` when more than one reading is inside and no group majority settled it.
fn resolve_ambiguity(
    scored: &[Vec<Scored>],
    chosen: &mut [Option<usize>],
    records: &[LocationInput],
) -> Vec<bool> {
    let unique_crs: Vec<Option<String>> = scored
        .iter()
        .map(|list| {
            let w: Vec<&Scored> = list.iter().filter(|s| s.within).collect();
            if w.len() == 1 {
                Some(w[0].crs.clone())
            } else {
                None
            }
        })
        .collect();

    let mut unresolved = vec![false; records.len()];
    for i in 0..records.len() {
        let within: Vec<usize> = scored[i]
            .iter()
            .enumerate()
            .filter(|(_, s)| s.within)
            .map(|(idx, _)| idx)
            .collect();
        if within.len() < 2 {
            continue;
        }
        let Some(group) = records[i].group_id.as_deref() else {
            unresolved[i] = true;
            continue;
        };
        let mut votes: Vec<String> = Vec::new();
        for (j, rec) in records.iter().enumerate() {
            if j == i {
                continue;
            }
            if rec.group_id.as_deref() != Some(group) {
                continue;
            }
            if let Some(crs) = &unique_crs[j] {
                votes.push(crs.clone());
            }
        }
        let adopted = majority(&votes)
            .and_then(|winner| {
                within
                    .iter()
                    .copied()
                    .find(|&idx| scored[i][idx].crs.eq_ignore_ascii_case(&winner))
            })
            .map(|idx| {
                chosen[i] = Some(idx);
            })
            .is_some();
        unresolved[i] = !adopted;
    }
    unresolved
}

fn majority(votes: &[String]) -> Option<String> {
    if votes.is_empty() {
        return None;
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for v in votes {
        *counts.entry(v.as_str()).or_insert(0) += 1;
    }
    let max = *counts.values().max()?;
    let winners: Vec<&str> = counts
        .into_iter()
        .filter(|(_, n)| *n == max)
        .map(|(k, _)| k)
        .collect();
    if winners.len() == 1 {
        Some(winners[0].to_string())
    } else {
        None
    }
}

fn materialise_row(
    rec: &LocationInput,
    list: &[Scored],
    chosen: Option<usize>,
    settings: &LocationSettings,
    unresolved: bool,
) -> LocationRow {
    let (Some(x_raw), Some(y_raw)) = (rec.x, rec.y) else {
        return LocationRow {
            id: rec.id.clone(),
            x_raw: rec.x,
            y_raw: rec.y,
            crs_read: None,
            x: None,
            y: None,
            lon: None,
            lat: None,
            dist_country_km: None,
            dist_group_km: None,
            flag: "no_coordinates".into(),
        };
    };
    if !x_raw.is_finite() || !y_raw.is_finite() {
        return LocationRow {
            id: rec.id.clone(),
            x_raw: Some(x_raw),
            y_raw: Some(y_raw),
            crs_read: None,
            x: None,
            y: None,
            lon: None,
            lat: None,
            dist_country_km: None,
            dist_group_km: None,
            flag: "no_coordinates".into(),
        };
    }

    let within_n = list.iter().filter(|s| s.within).count();
    let Some(idx) = chosen else {
        // Declared reading, for the report, even though it is outside.
        let declared = list.iter().find(|s| {
            s.crs.eq_ignore_ascii_case(&settings.declared_crs) && s.repair.is_none()
        });
        let (lon, lat, dist) = declared
            .map(|s| (Some(s.lon), Some(s.lat), Some(s.dist_km)))
            .unwrap_or((None, None, None));
        let (x, y) = if settings.null_outside {
            (None, None)
        } else {
            (Some(x_raw), Some(y_raw))
        };
        return LocationRow {
            id: rec.id.clone(),
            x_raw: Some(x_raw),
            y_raw: Some(y_raw),
            crs_read: Some(settings.declared_crs.clone()),
            x,
            y,
            lon,
            lat,
            dist_country_km: dist,
            dist_group_km: None,
            flag: "outside_country".into(),
        };
    };

    let hit = &list[idx];
    let declared_kept = hit.repair.is_none()
        && hit.crs.eq_ignore_ascii_case(&settings.declared_crs)
        && same_crs(&settings.target_crs, &settings.declared_crs);
    let (x, y) = if declared_kept {
        (x_raw, y_raw)
    } else {
        match project_xy(hit.lon, hit.lat, "EPSG:4326", &settings.target_crs) {
            Some((ox, oy)) => (ox, oy),
            None => (x_raw, y_raw),
        }
    };

    let mut parts: Vec<String> = Vec::new();
    if let Some(kind) = hit.repair {
        parts.push(format!("repaired: {kind}"));
    } else if hit.crs.eq_ignore_ascii_case(&settings.declared_crs) {
        parts.push("ok".into());
    } else {
        parts.push(format!("read_as {}", hit.crs));
    }
    if unresolved {
        parts.push("ambiguous".into());
    }
    let _ = within_n;

    LocationRow {
        id: rec.id.clone(),
        x_raw: Some(x_raw),
        y_raw: Some(y_raw),
        crs_read: Some(hit.crs.clone()),
        x: Some(x),
        y: Some(y),
        lon: Some(hit.lon),
        lat: Some(hit.lat),
        dist_country_km: Some(hit.dist_km),
        dist_group_km: None,
        flag: parts.join("; "),
    }
}

fn apply_group_distances(
    rows: &mut [LocationRow],
    records: &[LocationInput],
    group_max_km: f64,
) {
    let mut by_group: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, rec) in records.iter().enumerate() {
        if rows[i].flag.split("; ").any(|p| p == "outside_country" || p == "no_coordinates") {
            continue;
        }
        if rows[i].lon.is_none() {
            continue;
        }
        if let Some(g) = &rec.group_id {
            by_group.entry(g.clone()).or_default().push(i);
        }
    }
    for idxs in by_group.values() {
        if idxs.len() < 2 {
            continue;
        }
        let lons: Vec<f64> = idxs.iter().map(|&i| rows[i].lon.unwrap()).collect();
        let lats: Vec<f64> = idxs.iter().map(|&i| rows[i].lat.unwrap()).collect();
        let med = Point::new(median(&lons), median(&lats));
        for &i in idxs {
            let p = Point::new(rows[i].lon.unwrap(), rows[i].lat.unwrap());
            let km = p.haversine_distance(&med) / 1000.0;
            rows[i].dist_group_km = Some(km);
            if km > group_max_km {
                rows[i].flag = format!("{}; far_from_group", rows[i].flag);
            }
        }
    }
}

fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    if n == 0 {
        return f64::NAN;
    }
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

fn score_record(
    rec: &LocationInput,
    candidates: &[Reading],
    country: &MultiPolygon<f64>,
    tolerance_km: f64,
) -> Vec<Scored> {
    let (Some(x0), Some(y0)) = (rec.x, rec.y) else {
        return Vec::new();
    };
    if !x0.is_finite() || !y0.is_finite() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for cand in candidates {
        let (x, y) = adjusted_xy(x0, y0, cand);
        if cand.crs.eq_ignore_ascii_case("EPSG:4326") && (x.abs() > 180.0 || y.abs() > 90.0) {
            continue;
        }
        let Some((lon, lat)) = project_xy(x, y, &cand.crs, "EPSG:4326") else {
            continue;
        };
        if !lon.is_finite() || !lat.is_finite() || lat.abs() > 90.0 || lon.abs() > 180.0 {
            continue;
        }
        let dist_km = distance_to_country_km(Point::new(lon, lat), country);
        out.push(Scored {
            crs: cand.crs.clone(),
            repair: cand.repair,
            lon,
            lat,
            dist_km,
            within: dist_km <= tolerance_km,
        });
    }
    out
}

fn adjusted_xy(x: f64, y: f64, cand: &Reading) -> (f64, f64) {
    let (mut x, y) = if cand.swap { (y, x) } else { (x, y) };
    if cand.flip_lon {
        x = -x;
    }
    (x, y)
}

fn candidate_readings(
    country: &MultiPolygon<f64>,
    settings: &LocationSettings,
) -> Result<Vec<Reading>, String> {
    let (min_lon, min_lat, max_lon, max_lat) = bbox(country);
    let mut list: Vec<Reading> = Vec::new();
    push_unique(
        &mut list,
        Reading {
            crs: canonical_crs(&settings.declared_crs)?,
            repair: None,
            swap: false,
            flip_lon: false,
        },
    );
    for code in utm_codes_for_bbox(min_lon, min_lat, max_lon, max_lat) {
        push_unique(
            &mut list,
            Reading {
                crs: code,
                repair: None,
                swap: false,
                flip_lon: false,
            },
        );
    }
    push_unique(
        &mut list,
        Reading {
            crs: "EPSG:4326".into(),
            repair: None,
            swap: false,
            flip_lon: false,
        },
    );
    for extra in &settings.extra_crs {
        push_unique(
            &mut list,
            Reading {
                crs: canonical_crs(extra)?,
                repair: None,
                swap: false,
                flip_lon: false,
            },
        );
    }
    if settings.enable_repairs {
        let base: Vec<Reading> = list.clone();
        for b in &base {
            push_unique(
                &mut list,
                Reading {
                    crs: b.crs.clone(),
                    repair: Some("swapped"),
                    swap: true,
                    flip_lon: false,
                },
            );
        }
        push_unique(
            &mut list,
            Reading {
                crs: "EPSG:4326".into(),
                repair: Some("lon_sign"),
                swap: false,
                flip_lon: true,
            },
        );
    }
    Ok(list)
}

fn push_unique(list: &mut Vec<Reading>, reading: Reading) {
    let dup = list.iter().any(|e| {
        e.crs.eq_ignore_ascii_case(&reading.crs)
            && e.repair == reading.repair
            && e.swap == reading.swap
            && e.flip_lon == reading.flip_lon
    });
    if !dup {
        list.push(reading);
    }
}

fn utm_codes_for_bbox(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Vec<String> {
    let z0 = (((min_lon + 180.0) / 6.0).floor() as i32 + 1).clamp(1, 60);
    let z1 = (((max_lon + 180.0) / 6.0).floor() as i32 + 1).clamp(1, 60);
    let (z0, z1) = if z0 <= z1 { (z0, z1) } else { (z1, z0) };
    let mut codes = Vec::new();
    for z in z0..=z1 {
        if max_lat > 0.0 {
            codes.push(format!("EPSG:{}", 32600 + z));
        }
        if min_lat < 0.0 {
            codes.push(format!("EPSG:{}", 32700 + z));
        }
    }
    codes
}

fn bbox(mp: &MultiPolygon<f64>) -> (f64, f64, f64, f64) {
    let mut min_lon = f64::INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    for poly in &mp.0 {
        for c in poly.exterior().0.iter() {
            min_lon = min_lon.min(c.x);
            max_lon = max_lon.max(c.x);
            min_lat = min_lat.min(c.y);
            max_lat = max_lat.max(c.y);
        }
    }
    (min_lon, min_lat, max_lon, max_lat)
}

fn distance_to_country_km(pt: Point<f64>, country: &MultiPolygon<f64>) -> f64 {
    if country.intersects(&pt) || country.contains(&pt) {
        return 0.0;
    }
    let mut best = f64::INFINITY;
    for poly in &country.0 {
        let rings = std::iter::once(poly.exterior()).chain(poly.interiors());
        for ring in rings {
            let line = LineString::from(ring.clone());
            match line.closest_point(&pt) {
                Closest::Intersection(p) | Closest::SinglePoint(p) => {
                    let km = pt.haversine_distance(&p) / 1000.0;
                    if km < best {
                        best = km;
                    }
                }
                Closest::Indeterminate => {}
            }
        }
    }
    best
}

pub fn project_xy(x: f64, y: f64, from_crs: &str, to_crs: &str) -> Option<(f64, f64)> {
    if same_crs(from_crs, to_crs) {
        return if x.is_finite() && y.is_finite() {
            Some((x, y))
        } else {
            None
        };
    }
    let from = Proj::from_proj_string(&proj_string(from_crs).ok()?).ok()?;
    let to = Proj::from_proj_string(&proj_string(to_crs).ok()?).ok()?;
    let mut pt = if is_longlat(from_crs) {
        (x.to_radians(), y.to_radians(), 0.0)
    } else {
        (x, y, 0.0)
    };
    transform(&from, &to, &mut pt).ok()?;
    let (ox, oy) = if is_longlat(to_crs) {
        (pt.0.to_degrees(), pt.1.to_degrees())
    } else {
        (pt.0, pt.1)
    };
    if ox.is_finite() && oy.is_finite() {
        Some((ox, oy))
    } else {
        None
    }
}

fn is_longlat(crs: &str) -> bool {
    crs.eq_ignore_ascii_case("EPSG:4326")
}

fn same_crs(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn canonical_crs(crs: &str) -> Result<String, String> {
    let t = crs.trim();
    if t.is_empty() {
        return Err("declared CRS is empty".into());
    }
    if t.starts_with('+') {
        return Ok(t.to_string());
    }
    let up = t.to_ascii_uppercase().replace(' ', "");
    if let Some(code) = up.strip_prefix("EPSG:") {
        let n: i32 = code
            .parse()
            .map_err(|_| format!("unrecognised CRS '{crs}'"))?;
        if n == 4326 || (32601..=32660).contains(&n) || (32701..=32760).contains(&n) {
            return Ok(format!("EPSG:{n}"));
        }
        return Err(format!(
            "CRS EPSG:{n} is not supported. Use WGS 84 (EPSG:4326) or a WGS 84 UTM zone (EPSG:326xx / EPSG:327xx)."
        ));
    }
    Err(format!("unrecognised CRS '{crs}'"))
}

fn proj_string(crs: &str) -> Result<String, String> {
    if crs.starts_with('+') {
        return Ok(crs.to_string());
    }
    let crs = canonical_crs(crs)?;
    if crs.eq_ignore_ascii_case("EPSG:4326") {
        return Ok("+proj=longlat +datum=WGS84 +no_defs +type=crs".into());
    }
    let n: i32 = crs
        .trim_start_matches("EPSG:")
        .parse()
        .map_err(|_| format!("unrecognised CRS '{crs}'"))?;
    if (32601..=32660).contains(&n) {
        let z = n - 32600;
        return Ok(format!(
            "+proj=utm +zone={z} +datum=WGS84 +units=m +no_defs +type=crs"
        ));
    }
    if (32701..=32760).contains(&n) {
        let z = n - 32700;
        return Ok(format!(
            "+proj=utm +zone={z} +south +datum=WGS84 +units=m +no_defs +type=crs"
        ));
    }
    Err(format!("unrecognised CRS '{crs}'"))
}

/// Load a country outline. A user file (GeoJSON or Shapefile) wins.
/// Otherwise the geoBoundaries ADM0 simplified geometry is downloaded once
/// into `cache_dir` and reused. Offline, with nothing cached, this returns
/// an error that asks for a boundary file.
pub fn load_country_boundary(
    iso3: &str,
    user_path: Option<&Path>,
    cache_dir: &Path,
) -> Result<MultiPolygon<f64>, String> {
    if let Some(path) = user_path {
        if !path.as_os_str().is_empty() {
            return read_boundary_file(path);
        }
    }
    let iso = iso3.trim().to_ascii_uppercase();
    if iso.len() != 3 {
        return Err(format!(
            "country must be an ISO3 code (for example HND); got '{iso3}'"
        ));
    }
    let cached = cache_dir.join(format!("{iso}_ADM0.geojson"));
    if cached.is_file() {
        let text = fs::read_to_string(&cached).map_err(|e| e.to_string())?;
        return polygons_from_geojson(&text);
    }
    let text = download_geoboundaries(&iso).map_err(|e| {
        format!(
            "{e} No cached outline for {iso}. Supply a country boundary file (GeoJSON or Shapefile), or connect and try again. Outlines from geoBoundaries are © geoBoundaries (ODbL)."
        )
    })?;
    if let Some(parent) = cached.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&cached, &text).map_err(|e| e.to_string())?;
    polygons_from_geojson(&text)
}

pub fn default_boundary_cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    base.join("gfi-harmonizer").join("geoboundaries")
}

fn download_geoboundaries(iso3: &str) -> Result<String, String> {
    let api = format!("https://www.geoboundaries.org/api/current/gbOpen/{iso3}/ADM0/");
    let meta = ureq::get(&api)
        .call()
        .map_err(|e| format!("could not reach geoBoundaries ({e})"))?
        .into_string()
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&meta)
        .map_err(|e| format!("geoBoundaries response was not JSON ({e})"))?;
    let url = v
        .get("simplifiedGeometryGeoJSON")
        .and_then(|s| s.as_str())
        .ok_or_else(|| "geoBoundaries response has no simplifiedGeometryGeoJSON".to_string())?;
    ureq::get(url)
        .call()
        .map_err(|e| format!("could not download the country outline ({e})"))?
        .into_string()
        .map_err(|e| e.to_string())
}

pub fn read_boundary_file(path: &Path) -> Result<MultiPolygon<f64>, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "geojson" | "json" => {
            let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
            polygons_from_geojson(&text)
        }
        "shp" => polygons_from_shapefile(path),
        "gpkg" => Err(
            "GeoPackage boundaries are not read directly. Export the country outline to GeoJSON or a Shapefile and choose that file.".into(),
        ),
        other => Err(format!(
            "unsupported boundary file '.{other}'. Use GeoJSON or a Shapefile."
        )),
    }
}

fn polygons_from_geojson(text: &str) -> Result<MultiPolygon<f64>, String> {
    let gj: geojson::GeoJson = text
        .parse()
        .map_err(|e| format!("could not parse GeoJSON ({e})"))?;
    let mut polys: Vec<Polygon<f64>> = Vec::new();
    collect_geojson(&gj, &mut polys)?;
    dissolve(polys)
}

fn collect_geojson(gj: &geojson::GeoJson, out: &mut Vec<Polygon<f64>>) -> Result<(), String> {
    match gj {
        geojson::GeoJson::FeatureCollection(fc) => {
            for f in &fc.features {
                if let Some(g) = &f.geometry {
                    push_geometry(g, out)?;
                }
            }
        }
        geojson::GeoJson::Feature(f) => {
            if let Some(g) = &f.geometry {
                push_geometry(g, out)?;
            }
        }
        geojson::GeoJson::Geometry(g) => push_geometry(g, out)?,
    }
    Ok(())
}

fn push_geometry(g: &geojson::Geometry, out: &mut Vec<Polygon<f64>>) -> Result<(), String> {
    let geom: geo::Geometry<f64> = g
        .value
        .clone()
        .try_into()
        .map_err(|e| format!("could not read boundary geometry ({e})"))?;
    match geom {
        geo::Geometry::Polygon(p) => out.push(p),
        geo::Geometry::MultiPolygon(mp) => out.extend(mp.0),
        geo::Geometry::GeometryCollection(gc) => {
            for g in gc {
                match g {
                    geo::Geometry::Polygon(p) => out.push(p),
                    geo::Geometry::MultiPolygon(mp) => out.extend(mp.0),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn polygons_from_shapefile(path: &Path) -> Result<MultiPolygon<f64>, String> {
    let shapes = shapefile::read_shapes(path).map_err(|e| e.to_string())?;
    let mut polys: Vec<Polygon<f64>> = Vec::new();
    for shape in shapes {
        let geom = geo::Geometry::<f64>::try_from(shape).map_err(|e| e.to_string())?;
        match geom {
            geo::Geometry::Polygon(p) => polys.push(p),
            geo::Geometry::MultiPolygon(mp) => polys.extend(mp.0),
            _ => {}
        }
    }
    dissolve(polys)
}

fn dissolve(polys: Vec<Polygon<f64>>) -> Result<MultiPolygon<f64>, String> {
    if polys.is_empty() {
        return Err("boundary file has no polygons".into());
    }
    // One multipolygon is enough for "inside any part, including the boundary".
    // Pairwise union walks the rings recursively and overflows the stack on a
    // real country outline.
    Ok(MultiPolygon::new(polys))
}

pub fn polygon_from_wkt(wkt: &str) -> Result<MultiPolygon<f64>, String> {
    let poly: Polygon<f64> = wkt::TryFromWkt::try_from_wkt_str(wkt)
        .map_err(|e| format!("could not parse boundary WKT ({e})"))?;
    Ok(MultiPolygon::new(vec![poly]))
}

/// GeoJSON string of the outline, for the map preview.
pub fn boundary_geojson(country: &MultiPolygon<f64>) -> String {
    let geom = geojson::Geometry::new(geojson::Value::from(country));
    serde_json::to_string(&geom).unwrap_or_else(|_| "{}".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const COUNTRY_WKT: &str = "POLYGON ((-89.35 14.40, -88.20 15.70, -86.00 16.00, -84.00 15.90, -83.10 15.00, -84.50 14.60, -85.50 13.90, -87.30 12.98, -87.80 13.40, -89.35 14.40))";

    fn country() -> MultiPolygon<f64> {
        polygon_from_wkt(COUNTRY_WKT).unwrap()
    }

    fn settings() -> LocationSettings {
        LocationSettings {
            declared_crs: "EPSG:32616".into(),
            target_crs: "EPSG:32616".into(),
            ..LocationSettings::default()
        }
    }

    fn inside(lon: f64, lat: f64) -> bool {
        country().contains(&Point::new(lon, lat)) || country().intersects(&Point::new(lon, lat))
    }

    /// Four records 300 m apart along easting, recorded in `crs` from a true lon/lat.
    fn group_in_crs(group: &str, lon: f64, lat: f64, crs: &str) -> Vec<LocationInput> {
        let (e0, n0) = project_xy(lon, lat, "EPSG:4326", crs).unwrap();
        (0..4)
            .map(|i| LocationInput {
                id: format!("{group}-{i}"),
                x: Some(e0 + 300.0 * i as f64),
                y: Some(n0),
                group_id: Some(group.into()),
            })
            .collect()
    }

    #[test]
    fn utm_zones_for_honduras_are_16_and_17_north() {
        let codes = utm_codes_for_bbox(-89.35, 12.98, -83.10, 16.05);
        assert_eq!(codes, vec!["EPSG:32616".to_string(), "EPSG:32617".to_string()]);
    }

    #[test]
    fn base_zone16_interior_is_unchanged() {
        assert!(inside(-86.5, 14.8));
        let recs = group_in_crs("base", -86.5, 14.8, "EPSG:32616");
        let raw: Vec<(f64, f64)> = recs.iter().map(|r| (r.x.unwrap(), r.y.unwrap())).collect();
        let report = interpret(&recs, &country(), &settings()).unwrap();
        for (row, (x, y)) in report.rows.iter().zip(raw) {
            assert_eq!(row.flag, "ok", "{}", row.flag);
            assert_eq!(row.x.unwrap(), x);
            assert_eq!(row.y.unwrap(), y);
            assert_eq!(row.crs_read.as_deref(), Some("EPSG:32616"));
        }
    }

    #[test]
    fn zone17_is_rewritten_to_zone16() {
        let lon = -83.6;
        let lat = 15.1;
        assert!(inside(lon, lat), "test point must lie in the fake country");
        let recs = group_in_crs("z17", lon, lat, "EPSG:32617");
        let report = interpret(&recs, &country(), &settings()).unwrap();
        for (i, row) in report.rows.iter().enumerate() {
            assert!(
                row.flag.contains("read_as EPSG:32617"),
                "{} -> {}",
                row.id,
                row.flag
            );
            let true_lon = row.lon.unwrap();
            let true_lat = row.lat.unwrap();
            // The first record is the anchor; siblings are 300 m east in zone 17.
            let (e, n) = project_xy(true_lon, true_lat, "EPSG:4326", "EPSG:32616").unwrap();
            assert!(
                (row.x.unwrap() - e).abs() < 0.01 && (row.y.unwrap() - n).abs() < 0.01,
                "record {i} off by dx={} dy={}",
                row.x.unwrap() - e,
                row.y.unwrap() - n
            );
        }
        assert!(report.n_converted >= 4);
    }

    #[test]
    fn extended_zone16_east_is_kept() {
        let lon = -83.6;
        let lat = 15.1;
        assert!(inside(lon, lat));
        let recs = group_in_crs("ext", lon, lat, "EPSG:32616");
        let raw: Vec<(f64, f64)> = recs.iter().map(|r| (r.x.unwrap(), r.y.unwrap())).collect();
        let report = interpret(&recs, &country(), &settings()).unwrap();
        for (row, (x, y)) in report.rows.iter().zip(raw) {
            assert_eq!(row.flag, "ok", "{}", row.flag);
            assert_eq!(row.x.unwrap(), x);
            assert_eq!(row.y.unwrap(), y);
        }
    }

    #[test]
    fn degrees_are_read_as_wgs84_and_projected() {
        let lon = -86.5;
        let lat = 14.8;
        let mut recs = Vec::new();
        for i in 0..4 {
            recs.push(LocationInput {
                id: format!("deg-{i}"),
                x: Some(lon + 0.002 * i as f64),
                y: Some(lat),
                group_id: Some("deg".into()),
            });
        }
        let report = interpret(&recs, &country(), &settings()).unwrap();
        for row in &report.rows {
            assert!(row.flag.contains("read_as EPSG:4326"), "{}", row.flag);
            let (e, n) = project_xy(row.lon.unwrap(), row.lat.unwrap(), "EPSG:4326", "EPSG:32616").unwrap();
            assert!((row.x.unwrap() - e).abs() < 0.01);
            assert!((row.y.unwrap() - n).abs() < 0.01);
        }
    }

    #[test]
    fn garbage_is_nulled_and_mates_stay() {
        let mut recs = group_in_crs("g", -86.5, 14.8, "EPSG:32616");
        recs[2].x = Some(5000.0);
        recs[2].y = Some(5000.0);
        let report = interpret(&recs, &country(), &settings()).unwrap();
        assert_eq!(report.rows[2].flag, "outside_country");
        assert!(report.rows[2].x.is_none() && report.rows[2].y.is_none());
        assert_eq!(report.rows[2].x_raw, Some(5000.0));
        assert_eq!(report.rows[2].y_raw, Some(5000.0));
        for i in [0, 1, 3] {
            assert_eq!(report.rows[i].flag, "ok");
            assert!(report.rows[i].x.is_some());
        }
    }

    #[test]
    fn twenty_km_typo_is_far_from_group_but_kept() {
        let mut recs = group_in_crs("typo", -86.8, 14.6, "EPSG:32616");
        let x_typo = recs[3].x.unwrap() + 20_000.0;
        recs[3].x = Some(x_typo);
        let report = interpret(&recs, &country(), &settings()).unwrap();
        assert!(report.rows[3].flag.contains("far_from_group"), "{}", report.rows[3].flag);
        assert_eq!(report.rows[3].x.unwrap(), x_typo);
        for i in 0..3 {
            assert_eq!(report.rows[i].flag, "ok", "{}", report.rows[i].flag);
        }
    }

    #[test]
    fn coast_within_tolerance_is_ok() {
        let lon = -86.0;
        let lat = 16.009;
        let (e, n) = project_xy(lon, lat, "EPSG:4326", "EPSG:32616").unwrap();
        let recs: Vec<_> = (0..4)
            .map(|i| LocationInput {
                id: format!("coast-{i}"),
                x: Some(e + 300.0 * i as f64),
                y: Some(n),
                group_id: Some("coast".into()),
            })
            .collect();
        let report = interpret(&recs, &country(), &settings()).unwrap();
        for row in &report.rows {
            assert_eq!(row.flag, "ok", "{} dist={:?}", row.flag, row.dist_country_km);
            let d = row.dist_country_km.unwrap();
            assert!(d > 0.7 && d < 1.4, "dist {d}");
        }
    }

    #[test]
    fn missing_coordinates_are_flagged() {
        let mut recs = group_in_crs("miss", -86.5, 14.8, "EPSG:32616");
        recs.push(LocationInput {
            id: "miss-x".into(),
            x: None,
            y: None,
            group_id: Some("miss".into()),
        });
        let report = interpret(&recs, &country(), &settings()).unwrap();
        assert_eq!(report.rows.last().unwrap().flag, "no_coordinates");
    }

    /// Two patches far enough apart that one easting/northing pair is inside
    /// both as zone 16 and as zone 17, while nearby zone-17 mates are not.
    fn split_country(lon_w: f64, lat_w: f64, lon_e: f64, lat_e: f64) -> MultiPolygon<f64> {
        fn patch(lon: f64, lat: f64, half_lon: f64, half_lat: f64) -> Polygon<f64> {
            Polygon::new(
                LineString::from(vec![
                    (lon - half_lon, lat - half_lat),
                    (lon + half_lon, lat - half_lat),
                    (lon + half_lon, lat + half_lat),
                    (lon - half_lon, lat + half_lat),
                    (lon - half_lon, lat - half_lat),
                ]),
                vec![],
            )
        }
        MultiPolygon::new(vec![
            patch(lon_w, lat_w, 0.003, 0.003),
            patch(lon_e, lat_e, 0.08, 0.05),
        ])
    }

    #[test]
    fn ambiguity_follows_unambiguous_group_mates() {
        let lon = -89.2;
        let lat = 14.8;
        let (e, n) = project_xy(lon, lat, "EPSG:4326", "EPSG:32616").unwrap();
        let (lon_e, lat_e) = project_xy(e, n, "EPSG:32617", "EPSG:4326").unwrap();
        // Mates sit just east of the zone-17 landing. Their zone-16 ghosts
        // fall outside the small western patch, so only the shared metres
        // have two readings inside.
        let mate_lon = lon_e + 0.045;
        let c = split_country(lon, lat, lon_e + 0.025, lat_e);
        let mut s = settings();
        s.group_max_km = 20.0;
        let mut mates = group_in_crs("amb", mate_lon, lat_e, "EPSG:32617");
        mates.push(LocationInput {
            id: "amb-both".into(),
            x: Some(e),
            y: Some(n),
            group_id: Some("amb".into()),
        });
        let report = interpret(&mates, &c, &s).unwrap();
        let both = report.rows.iter().find(|r| r.id == "amb-both").unwrap();
        assert_eq!(both.crs_read.as_deref(), Some("EPSG:32617"), "{}", both.flag);
        assert!(both.flag.contains("read_as EPSG:32617"), "{}", both.flag);
        assert!(!both.flag.contains("ambiguous"), "{}", both.flag);
        for row in report.rows.iter().filter(|r| r.id != "amb-both") {
            assert!(
                row.flag.contains("read_as EPSG:32617"),
                "{} dist={:?}",
                row.flag,
                row.dist_country_km
            );
        }
    }

    #[test]
    fn unresolved_dual_reading_is_flagged_ambiguous() {
        let lon = -89.2;
        let lat = 14.8;
        let (e, n) = project_xy(lon, lat, "EPSG:4326", "EPSG:32616").unwrap();
        let (lon_e, lat_e) = project_xy(e, n, "EPSG:32617", "EPSG:4326").unwrap();
        let c = split_country(lon, lat, lon_e, lat_e);
        let rec = LocationInput {
            id: "solo".into(),
            x: Some(e),
            y: Some(n),
            group_id: None,
        };
        let report = interpret(&[rec], &c, &settings()).unwrap();
        let row = &report.rows[0];
        assert!(row.flag.contains("ok"), "{}", row.flag);
        assert!(row.flag.contains("ambiguous"), "{}", row.flag);
        assert_eq!(row.x.unwrap(), e);
        assert_eq!(row.y.unwrap(), n);
    }

    #[test]
    fn user_boundary_file_overrides_download() {
        let dir = std::env::temp_dir().join("gfi-harmonizer-boundary-test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("custom.geojson");
        let outline = country();
        fs::write(&path, boundary_geojson(&outline)).unwrap();
        let loaded = load_country_boundary("XXX", Some(path.as_path()), &dir).unwrap();
        let p = Point::new(-86.5, 14.8);
        assert!(loaded.contains(&p) || loaded.intersects(&p));
    }

    #[test]
    #[ignore = "downloads the Honduras outline from geoBoundaries"]
    fn online_honduras_geoboundaries() {
        let dir = std::env::temp_dir().join("gfi-harmonizer-geoboundaries-test");
        let country = load_country_boundary("HND", None, &dir).unwrap();
        let again = load_country_boundary("HND", None, &dir).unwrap();
        assert!(!again.0.is_empty());
        let cases = [
            (-87.21, 14.08, "EPSG:32616", "ok"),
            (-89.15, 14.84, "EPSG:32616", "ok"),
            (-83.90, 15.10, "EPSG:32617", "read_as EPSG:32617"),
            (-83.90, 15.10, "EPSG:32616", "ok"),
        ];
        for (lon, lat, recorded, expect) in cases {
            let (x, y) = project_xy(lon, lat, "EPSG:4326", recorded).unwrap();
            let rec = LocationInput {
                id: format!("{recorded}-{lon}"),
                x: Some(x),
                y: Some(y),
                group_id: Some("hn".into()),
            };
            let s = LocationSettings {
                declared_crs: "EPSG:32616".into(),
                target_crs: "EPSG:32616".into(),
                ..LocationSettings::default()
            };
            let report = interpret(&[rec], &country, &s).unwrap();
            assert!(
                report.rows[0].flag.contains(expect),
                "{recorded} {lon},{lat} -> {}",
                report.rows[0].flag
            );
        }
    }

    #[test]
    fn repairs_fix_missing_longitude_sign_and_swapped_axes() {
        let mut s = settings();
        s.enable_repairs = true;
        // (86.8, 14.6) is the western-hemisphere point with the minus sign dropped.
        let dropped = LocationInput {
            id: "sign".into(),
            x: Some(86.8),
            y: Some(14.6),
            group_id: Some("rep".into()),
        };
        // Lat/lon swapped relative to (-86.8, 14.6).
        let swapped = LocationInput {
            id: "swap".into(),
            x: Some(14.6),
            y: Some(-86.8),
            group_id: Some("rep".into()),
        };
        let report = interpret(&[dropped, swapped], &country(), &s).unwrap();
        assert!(
            report.rows[0].flag.contains("repaired: lon_sign"),
            "{}",
            report.rows[0].flag
        );
        assert!((report.rows[0].lon.unwrap() - (-86.8)).abs() < 1e-6);
        assert!((report.rows[0].lat.unwrap() - 14.6).abs() < 1e-6);
        assert!(
            report.rows[1].flag.contains("repaired: swapped"),
            "{}",
            report.rows[1].flag
        );
        assert!((report.rows[1].lon.unwrap() - (-86.8)).abs() < 1e-6);
        assert!((report.rows[1].lat.unwrap() - 14.6).abs() < 1e-6);
    }

    #[test]
    fn wgs84_target_leaves_degree_values_unchanged_when_declared() {
        let s = LocationSettings {
            declared_crs: "EPSG:4326".into(),
            target_crs: "EPSG:4326".into(),
            ..LocationSettings::default()
        };
        let rec = LocationInput {
            id: "ll".into(),
            x: Some(-86.5),
            y: Some(14.8),
            group_id: Some("ll".into()),
        };
        let report = interpret(&[rec], &country(), &s).unwrap();
        assert_eq!(report.rows[0].flag, "ok");
        assert_eq!(report.rows[0].x.unwrap(), -86.5);
        assert_eq!(report.rows[0].y.unwrap(), 14.8);
    }

    /// Mapping-step case: UTM columns, declared system left at WGS 84, optionally
    /// with easting and northing in the wrong columns.
    #[test]
    fn utm_is_found_without_a_declared_system_even_when_axes_are_swapped() {
        let s = LocationSettings {
            declared_crs: "EPSG:4326".into(),
            target_crs: "EPSG:4326".into(),
            enable_repairs: true,
            ..LocationSettings::default()
        };
        let (e, n) = project_xy(-86.8, 14.6, "EPSG:4326", "EPSG:32616").unwrap();
        let straight = LocationInput { id: "a".into(), x: Some(e), y: Some(n), group_id: Some("g".into()) };
        let swapped = LocationInput { id: "b".into(), x: Some(n), y: Some(e), group_id: Some("g".into()) };
        let report = interpret(&[straight, swapped], &country(), &s).unwrap();
        for row in &report.rows {
            assert!(row.lon.is_some() && row.lat.is_some(), "{} -> {}", row.id, row.flag);
            assert!((row.lon.unwrap() - (-86.8)).abs() < 1e-4, "{} -> {} {:?}", row.id, row.flag, row.lon);
            assert!((row.lat.unwrap() - 14.6).abs() < 1e-4, "{} -> {} {:?}", row.id, row.flag, row.lat);
        }
    }
}
