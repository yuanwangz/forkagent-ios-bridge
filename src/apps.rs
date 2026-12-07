//! Dynamic iOS installed-app parsing and name-to-Bundle-ID resolution.
//!
//! No hardcoded app alias tables: all display names and bundle IDs come directly
//! from the device's `installation_proxy` service (filtering `SBAppTags: ["hidden"]`
//! system daemons so names like "Settings" resolve to the real user-facing app).

use std::collections::HashMap;

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppEntry {
    pub bundle_id: String,
    pub display_name: String,
    pub bundle_name: String,
    pub is_user: bool,
}

impl AppEntry {
    /// Primary user-visible name (prefers localized `CFBundleDisplayName` over `CFBundleName`).
    pub fn primary_name(&self) -> &str {
        if !self.display_name.is_empty() {
            &self.display_name
        } else if !self.bundle_name.is_empty() {
            &self.bundle_name
        } else {
            &self.bundle_id
        }
    }
}

/// Returns true if `query` already looks like a reverse-DNS Bundle ID
/// (contains a dot and no whitespace), so it can be launched directly.
pub fn looks_like_bundle_id(query: &str) -> bool {
    let q = query.trim();
    !q.is_empty() && q.contains('.') && !q.chars().any(char::is_whitespace)
}

/// Parses the `LookupResult` dictionary returned by `com.apple.mobile.installation_proxy` `Lookup`.
///
/// Drops entries tagged with `SBAppTags: ["hidden"]` (internal system services that
/// often duplicate user-facing names). Sorts user apps ahead of system apps.
pub fn parse_lookup_result(lookup: HashMap<String, plist::Value>) -> Vec<AppEntry> {
    let mut out: Vec<AppEntry> = lookup
        .into_iter()
        .filter_map(|(bid, val)| parse_app_dict(Some(&bid), val.as_dictionary()?))
        .collect();
    sort_apps(&mut out);
    out
}

/// Parses the list of application dictionaries returned by `installation_proxy` `Browse`.
pub fn parse_browse_result(items: Vec<plist::Value>) -> Vec<AppEntry> {
    let mut out: Vec<AppEntry> = items
        .into_iter()
        .filter_map(|val| parse_app_dict(None, val.as_dictionary()?))
        .collect();
    sort_apps(&mut out);
    out
}

fn parse_app_dict(fallback_bid: Option<&str>, dict: &plist::Dictionary) -> Option<AppEntry> {
    let hidden = dict
        .get("SBAppTags")
        .and_then(|v| v.as_array())
        .is_some_and(|tags| tags.iter().any(|t| t.as_string() == Some("hidden")));
    if hidden {
        return None;
    }
    let bundle_id = dict
        .get("CFBundleIdentifier")
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .or(fallback_bid)
        .unwrap_or("")
        .to_owned();
    if bundle_id.is_empty() {
        return None;
    }
    let display_name = dict
        .get("CFBundleDisplayName")
        .and_then(|v| v.as_string())
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let bundle_name = dict
        .get("CFBundleName")
        .and_then(|v| v.as_string())
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let app_type = dict
        .get("ApplicationType")
        .and_then(|v| v.as_string())
        .unwrap_or("");
    let is_user = app_type.eq_ignore_ascii_case("User");
    Some(AppEntry {
        bundle_id,
        display_name,
        bundle_name,
        is_user,
    })
}

fn sort_apps(out: &mut [AppEntry]) {
    out.sort_by(|a, b| {
        b.is_user
            .cmp(&a.is_user)
            .then_with(|| a.primary_name().cmp(b.primary_name()))
            .then_with(|| a.bundle_id.cmp(&b.bundle_id))
    });
}

/// Resolves a human app query against installed apps in strict priority order:
/// 1. Exact case-insensitive match on `display_name`, `bundle_name`, or `bundle_id`
///    (user apps before system apps).
/// 2. Case-insensitive substring match on `display_name` or `bundle_name`
///    (user apps before system apps; shorter name wins ties so "Foo" beats "Foo Helper").
/// 3. Case-insensitive substring match on `bundle_id` (user apps before system apps).
pub fn resolve_app<'a>(query: &str, apps: &'a [AppEntry]) -> Option<&'a AppEntry> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let needle = q.to_lowercase();

    for want_user in [true, false] {
        if let Some(hit) = apps.iter().find(|a| {
            a.is_user == want_user
                && (a.display_name.to_lowercase() == needle
                    || a.bundle_name.to_lowercase() == needle
                    || a.bundle_id.to_lowercase() == needle)
        }) {
            return Some(hit);
        }
    }

    for want_user in [true, false] {
        let best = apps
            .iter()
            .filter(|a| {
                a.is_user == want_user
                    && (a.display_name.to_lowercase().contains(&needle)
                        || a.bundle_name.to_lowercase().contains(&needle))
            })
            .min_by_key(|a| a.primary_name().chars().count());
        if best.is_some() {
            return best;
        }
    }

    for want_user in [true, false] {
        let best = apps
            .iter()
            .filter(|a| a.is_user == want_user && a.bundle_id.to_lowercase().contains(&needle))
            .min_by_key(|a| a.bundle_id.len());
        if best.is_some() {
            return best;
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::{Dictionary, Value};

    fn mk(
        bid: &str,
        display: Option<&str>,
        bundle: Option<&str>,
        app_type: &str,
        hidden: bool,
    ) -> (String, Value) {
        let mut d = Dictionary::new();
        d.insert("CFBundleIdentifier".into(), Value::String(bid.into()));
        if let Some(s) = display {
            d.insert("CFBundleDisplayName".into(), Value::String(s.into()));
        }
        if let Some(s) = bundle {
            d.insert("CFBundleName".into(), Value::String(s.into()));
        }
        d.insert("ApplicationType".into(), Value::String(app_type.into()));
        if hidden {
            d.insert(
                "SBAppTags".into(),
                Value::Array(vec![Value::String("hidden".into())]),
            );
        }
        (bid.into(), Value::Dictionary(d))
    }

    fn sample_apps() -> Vec<AppEntry> {
        parse_lookup_result(HashMap::from([
            mk("com.apple.NewDeviceSetupUIService", Some("Settings"), None, "System", true),
            mk("com.apple.Preferences", Some("Settings"), Some("Preferences"), "System", false),
            mk("com.apple.mobilesafari", Some("Safari"), None, "System", false),
            mk("com.example.food", Some("Food"), Some("FoodApp"), "User", false),
            mk("com.example.food.express", Some("Food Express"), None, "User", false),
            mk("com.example.settings.helper", Some("Settings Helper"), None, "User", false),
        ]))
    }

    #[test]
    fn filters_hidden_services_and_sorts_user_first() {
        let apps = sample_apps();
        assert!(apps.iter().all(|a| a.bundle_id != "com.apple.NewDeviceSetupUIService"));
        assert!(apps[0].is_user);
        assert!(apps.iter().any(|a| a.bundle_id == "com.apple.Preferences"));
    }

    #[test]
    fn exact_system_beats_substring_user() {
        let apps = sample_apps();
        assert_eq!(
            resolve_app("Settings", &apps).map(|a| a.bundle_id.as_str()),
            Some("com.apple.Preferences")
        );
    }

    #[test]
    fn shorter_name_wins_substring_tie() {
        let apps = sample_apps();
        assert_eq!(
            resolve_app("food", &apps).map(|a| a.bundle_id.as_str()),
            Some("com.example.food")
        );
        assert_eq!(
            resolve_app("express", &apps).map(|a| a.bundle_id.as_str()),
            Some("com.example.food.express")
        );
    }

    #[test]
    fn bundle_id_detection_and_missing_app() {
        assert!(looks_like_bundle_id("com.apple.Preferences"));
        assert!(!looks_like_bundle_id("Food Express"));
        assert!(!looks_like_bundle_id(""));
        let apps = sample_apps();
        assert!(resolve_app("NonexistentApp", &apps).is_none());
    }
}
