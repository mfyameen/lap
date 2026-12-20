//! Google Photos Takeout JSON sidecars: parsing and photo-to-JSON matching.
//!
//! Takeout writes one JSON file per photo (`IMG_1234.JPG.supplemental-metadata.json`,
//! or `IMG_1234.JPG.json` in older exports). This module is read-only and has no
//! side effects: it turns such a file into [`TakeoutMetadata`] and finds the JSON
//! that belongs to a media file. Merging into the catalog is the caller's job.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;

const SUPPLEMENTAL: &str = "supplemental-metadata";
/// Takeout cuts JSON file names (without `.json`) to this many characters.
const TRUNCATION_LIMIT: usize = 46;
const MAX_JSON_BYTES: u64 = 4 * 1024 * 1024;
/// Suffixes Takeout appends to edited copies, which have no JSON of their own.
const EDITED_SUFFIXES: &[&str] = &["-edited", "-bearbeitet", "-modifié", "-editado", "-modificato", "-edytowane"];

/// Fields Lap can use from a Takeout JSON. `None` means the field was absent or unusable.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TakeoutMetadata {
    /// Original file name Google recorded (`title`).
    pub original_name: Option<String>,
    pub description: Option<String>,
    /// Capture time as Unix seconds (`photoTakenTime`, UTC). Never the upload time.
    pub taken_timestamp: Option<i64>,
    /// `(latitude, longitude, altitude)`; `(0, 0)` placeholders are dropped.
    pub gps: Option<(f64, f64, Option<f64>)>,
    pub favorited: Option<bool>,
    pub people: Vec<String>,
    pub trashed: bool,
    pub archived: bool,
}

pub fn parse_takeout_json(text: &str) -> Result<TakeoutMetadata, String> {
    let root: Value = serde_json::from_str(text).map_err(|e| format!("Invalid Takeout JSON: {e}"))?;
    let object = root.as_object().ok_or("Takeout JSON is not an object")?;

    let text_field = |name: &str| {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };

    let taken_timestamp = object
        .get("photoTakenTime")
        .and_then(|t| t.get("timestamp"))
        .and_then(|v| match v {
            Value::String(s) => s.trim().parse::<i64>().ok(),
            Value::Number(n) => n.as_i64(),
            _ => None,
        })
        // 0 is Google's "unknown"; negative/absurd values are corrupt.
        .filter(|ts| (1..=32_503_680_000).contains(ts));

    let gps = ["geoData", "geoDataExif"]
        .iter()
        .find_map(|key| object.get(*key).and_then(parse_geo));

    let people = object
        .get("people")
        .and_then(Value::as_array)
        .map(|list| {
            let mut names: Vec<String> = Vec::new();
            for name in list
                .iter()
                .filter_map(|p| p.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|n| !n.is_empty())
            {
                if !names.iter().any(|n| n == name) {
                    names.push(name.to_owned());
                }
            }
            names
        })
        .unwrap_or_default();

    let flag = |name: &str| object.get(name).and_then(Value::as_bool);

    Ok(TakeoutMetadata {
        original_name: text_field("title"),
        description: text_field("description"),
        taken_timestamp,
        gps,
        favorited: flag("favorited"),
        people,
        trashed: flag("trashed").unwrap_or(false),
        archived: flag("archived").unwrap_or(false),
    })
}

fn parse_geo(value: &Value) -> Option<(f64, f64, Option<f64>)> {
    let lat = value.get("latitude")?.as_f64()?;
    let lon = value.get("longitude")?.as_f64()?;
    if !lat.is_finite() || !lon.is_finite() || lat.abs() > 90.0 || lon.abs() > 180.0 {
        return None;
    }
    // Takeout writes 0/0 when a photo has no location.
    if lat == 0.0 && lon == 0.0 {
        return None;
    }
    let altitude = value
        .get("altitude")
        .and_then(Value::as_f64)
        .filter(|a| a.is_finite() && *a != 0.0);
    Some((lat, lon, altitude))
}

/// Reads and parses a Takeout JSON file (size-limited).
pub fn read_takeout_json(path: &Path) -> Result<TakeoutMetadata, String> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return Err("Takeout JSON exceeds 4 MiB".into());
    }
    parse_takeout_json(&String::from_utf8_lossy(&bytes))
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

/// Splits a trailing duplicate counter: `"IMG_1(2)"` -> (`"IMG_1"`, Some(2)).
fn split_counter(text: &str) -> (&str, Option<u32>) {
    if let Some(open) = text.rfind('(') {
        if let Some(digits) = text[open + 1..].strip_suffix(')') {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = digits.parse() {
                    return (&text[..open], Some(n));
                }
            }
        }
    }
    (text, None)
}

/// Normalizes a media file name to the form Takeout uses in JSON names:
/// the duplicate counter moves from before the extension to after it.
/// `IMG_1(1).JPG` -> (`IMG_1.JPG`, Some(1)).
fn media_key(file_name: &str) -> (String, Option<u32>) {
    match file_name.rfind('.') {
        Some(dot) if dot > 0 => {
            let (stem, ext) = file_name.split_at(dot);
            let (base, counter) = split_counter(stem);
            (format!("{base}{ext}"), counter)
        }
        _ => {
            let (base, counter) = split_counter(file_name);
            (base.to_owned(), counter)
        }
    }
}

/// How well a JSON file name fits a media key; lower is better.
fn json_fit(json_name: &str, media: &(String, Option<u32>)) -> Option<u8> {
    let stem = json_name
        .get(..json_name.len().checked_sub(5)?)
        .filter(|_| json_name.len() > 5 && json_name[json_name.len() - 5..].eq_ignore_ascii_case(".json"))?;
    let (stem, counter) = split_counter(stem);
    if counter != media.1 {
        return None;
    }
    let stem = stem.to_lowercase();
    let name = media.0.to_lowercase();

    if stem == format!("{name}.{SUPPLEMENTAL}") {
        return Some(0);
    }
    if stem == name {
        return Some(1); // legacy `IMG_1.JPG.json`
    }
    // `.supplemental-metadata` cut short (`.supplemental-metadat`, `.supplemental-m`, ...).
    if let Some(rest) = stem.strip_prefix(&format!("{name}.")) {
        if !rest.is_empty() && SUPPLEMENTAL.starts_with(rest) {
            return Some(2);
        }
    }
    // Whole name cut at the limit, possibly inside the media name itself.
    let full = format!("{name}.{SUPPLEMENTAL}");
    if stem.chars().count() == TRUNCATION_LIMIT && full.starts_with(&stem) {
        return Some(3);
    }
    None
}

/// Strips an `-edited` style suffix from a media stem, if present.
fn original_of_edited(file_name: &str) -> Option<String> {
    let dot = file_name.rfind('.').filter(|d| *d > 0)?;
    let (stem, ext) = file_name.split_at(dot);
    let (base, counter) = split_counter(stem);
    let lower = base.to_lowercase();
    EDITED_SUFFIXES.iter().find_map(|suffix| {
        lower.ends_with(suffix).then(|| {
            let kept = &base[..base.len() - suffix.len()];
            match counter {
                Some(n) => format!("{kept}({n}){ext}"),
                None => format!("{kept}{ext}"),
            }
        })
    })
}

/// Picks the JSON name (from `json_names`, plain file names) belonging to `media_name`.
/// An exact match for the media file wins over a match for its unedited original.
pub fn match_takeout_json<'a>(media_name: &str, json_names: &'a [String]) -> Option<&'a str> {
    let best = |name: &str| -> Option<&'a str> {
        let key = media_key(name);
        json_names
            .iter()
            .filter_map(|json| json_fit(json, &key).map(|fit| (fit, json.as_str())))
            // Best fit first; ties resolved by name so results are deterministic.
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)))
            .map(|(_, json)| json)
    };
    best(media_name).or_else(|| original_of_edited(media_name).and_then(|original| best(&original)))
}

/// Finds the Takeout JSON next to `media_path`, if any.
pub fn find_takeout_json(media_path: &Path) -> Option<PathBuf> {
    let parent = media_path.parent()?;
    let media_name = media_path.file_name()?.to_str()?;
    let json_names: Vec<String> = fs::read_dir(parent)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.len() > 5 && name[name.len() - 5..].eq_ignore_ascii_case(".json"))
        .collect();
    match_takeout_json(media_name, &json_names).map(|name| parent.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn matched<'a>(media: &str, json: &'a [String]) -> Option<&'a str> {
        match_takeout_json(media, json)
    }

    #[test]
    fn parses_typical_takeout_file() {
        let meta = parse_takeout_json(
            r#"{
              "title": "IMG_1234.JPG",
              "description": "  Beach day ",
              "creationTime": {"timestamp": "1700000999"},
              "photoTakenTime": {"timestamp": "1700000000", "formatted": "x"},
              "geoData": {"latitude": 37.5, "longitude": -122.25, "altitude": 12.5},
              "favorited": true,
              "people": [{"name": "Ann"}, {"name": "Ann"}, {"name": " "}, {"name": "Bo"}],
              "trashed": true
            }"#,
        )
        .unwrap();
        assert_eq!(meta.original_name.as_deref(), Some("IMG_1234.JPG"));
        assert_eq!(meta.description.as_deref(), Some("Beach day"));
        assert_eq!(meta.taken_timestamp, Some(1_700_000_000));
        assert_eq!(meta.gps, Some((37.5, -122.25, Some(12.5))));
        assert_eq!(meta.favorited, Some(true));
        assert_eq!(meta.people, vec!["Ann", "Bo"]);
        assert!(meta.trashed);
        assert!(!meta.archived);
    }

    #[test]
    fn upload_time_is_never_used_as_capture_time() {
        let meta = parse_takeout_json(r#"{"creationTime": {"timestamp": "1700000999"}}"#).unwrap();
        assert_eq!(meta.taken_timestamp, None);
    }

    #[test]
    fn zero_location_and_unknown_time_are_dropped() {
        let meta = parse_takeout_json(
            r#"{"photoTakenTime": {"timestamp": "0"},
                "geoData": {"latitude": 0.0, "longitude": 0.0, "altitude": 0.0},
                "geoDataExif": {"latitude": 0.0, "longitude": 0.0, "altitude": 0.0},
                "description": ""}"#,
        )
        .unwrap();
        assert_eq!(meta.taken_timestamp, None);
        assert_eq!(meta.gps, None);
        assert_eq!(meta.description, None);
    }

    #[test]
    fn falls_back_to_exif_location_and_rejects_out_of_range() {
        let meta = parse_takeout_json(
            r#"{"geoData": {"latitude": 91.0, "longitude": 10.0},
                "geoDataExif": {"latitude": 48.85, "longitude": 2.35, "altitude": 0.0}}"#,
        )
        .unwrap();
        assert_eq!(meta.gps, Some((48.85, 2.35, None)));
    }

    #[test]
    fn rejects_non_object_json() {
        assert!(parse_takeout_json("[]").is_err());
        assert!(parse_takeout_json("not json").is_err());
    }

    #[test]
    fn matches_current_and_legacy_names() {
        let json = names(&["IMG_1234.JPG.supplemental-metadata.json", "IMG_9.JPG.json"]);
        assert_eq!(matched("IMG_1234.JPG", &json), Some("IMG_1234.JPG.supplemental-metadata.json"));
        assert_eq!(matched("IMG_9.JPG", &json), Some("IMG_9.JPG.json"));
        assert_eq!(matched("IMG_5.JPG", &json), None);
    }

    #[test]
    fn is_case_insensitive() {
        let json = names(&["img_1234.jpg.supplemental-metadata.JSON"]);
        assert_eq!(matched("IMG_1234.JPG", &json), Some("img_1234.jpg.supplemental-metadata.JSON"));
    }

    #[test]
    fn matches_truncated_suffix() {
        let json = names(&["IMG_1234.JPG.supplemental-metadat.json", "PXL_1.jpg.supplemental-m.json"]);
        assert_eq!(matched("IMG_1234.JPG", &json), Some("IMG_1234.JPG.supplemental-metadat.json"));
        assert_eq!(matched("PXL_1.jpg", &json), Some("PXL_1.jpg.supplemental-m.json"));
    }

    #[test]
    fn matches_name_truncated_at_limit() {
        let media = "20190812_123456_a_really_long_file_name_here.jpg";
        let full = format!("{media}.{SUPPLEMENTAL}");
        let cut: String = full.chars().take(TRUNCATION_LIMIT).collect();
        let json = names(&[&format!("{cut}.json")]);
        assert_eq!(matched(media, &json), Some(format!("{cut}.json").as_str()));
        // A short, unrelated prefix that is not at the limit must not match.
        let short = names(&["20190812_123456.json"]);
        assert_eq!(matched(media, &short), None);
    }

    #[test]
    fn duplicate_counter_moves_after_extension() {
        let json = names(&[
            "IMG_1234.JPG.supplemental-metadata.json",
            "IMG_1234.JPG.supplemental-metadata(1).json",
            "IMG_1234.JPG(2).json",
        ]);
        assert_eq!(matched("IMG_1234.JPG", &json), Some("IMG_1234.JPG.supplemental-metadata.json"));
        assert_eq!(matched("IMG_1234(1).JPG", &json), Some("IMG_1234.JPG.supplemental-metadata(1).json"));
        assert_eq!(matched("IMG_1234(2).JPG", &json), Some("IMG_1234.JPG(2).json"));
        assert_eq!(matched("IMG_1234(3).JPG", &json), None);
    }

    #[test]
    fn edited_copy_uses_original_json_but_prefers_its_own() {
        let json = names(&["IMG_1234.JPG.supplemental-metadata.json"]);
        assert_eq!(matched("IMG_1234-edited.JPG", &json), Some("IMG_1234.JPG.supplemental-metadata.json"));
        assert_eq!(matched("IMG_1234-bearbeitet.JPG", &json), Some("IMG_1234.JPG.supplemental-metadata.json"));
        let own = names(&[
            "IMG_1234.JPG.supplemental-metadata.json",
            "IMG_1234-edited.JPG.supplemental-metadata.json",
        ]);
        assert_eq!(
            matched("IMG_1234-edited.JPG", &own),
            Some("IMG_1234-edited.JPG.supplemental-metadata.json")
        );
    }

    #[test]
    fn does_not_match_other_files_with_shared_prefix() {
        let json = names(&["IMG_12.JPG.supplemental-metadata.json"]);
        assert_eq!(matched("IMG_1.JPG", &json), None);
        assert_eq!(matched("IMG_123.JPG", &json), None);
        // `.supplemental-metadata` must not be accepted for a different extension.
        assert_eq!(matched("IMG_12.PNG", &json), None);
    }

    #[test]
    fn find_in_directory_reads_json_next_to_media() {
        let dir = std::env::temp_dir().join(format!("lap-takeout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("IMG_1.JPG"), b"x").unwrap();
        fs::write(
            dir.join("IMG_1.JPG.supplemental-metadata.json"),
            r#"{"description": "hi", "photoTakenTime": {"timestamp": "1600000000"}}"#,
        )
        .unwrap();
        let found = find_takeout_json(&dir.join("IMG_1.JPG")).unwrap();
        let meta = read_takeout_json(&found).unwrap();
        assert_eq!(meta.description.as_deref(), Some("hi"));
        assert_eq!(meta.taken_timestamp, Some(1_600_000_000));
        assert_eq!(find_takeout_json(&dir.join("IMG_2.JPG")), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
