//! Dependency-free translations. Spanish message IDs remain the stable keys.

use std::collections::HashMap;
use std::sync::RwLock;

pub const LANGUAGES: [(&str, &str); 5] =
    [("auto", "Sistema"), ("es", "Español"), ("en", "English"), ("fr", "Français"), ("pt", "Português")];

static CATALOG: RwLock<Option<(String, HashMap<String, String>)>> = RwLock::new(None);

fn source(language: &str) -> &'static str {
    match language {
        "en" => include_str!("../locales/en.json"),
        "fr" => include_str!("../locales/fr.json"),
        "pt" => include_str!("../locales/pt.json"),
        _ => include_str!("../locales/es.json"),
    }
}

pub fn resolve_language(value: &str, env: &dyn Fn(&str) -> Option<String>) -> &'static str {
    let mut value = value.to_string();
    if value == "auto" {
        value = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|k| env(k).filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "en".into());
    }
    let code = value.split(':').next().unwrap_or("").split('.').next().unwrap_or("");
    let code = code.replace('-', "_");
    let code = code.split('_').next().unwrap_or("").to_lowercase();
    match code.as_str() {
        "es" => "es",
        "fr" => "fr",
        "pt" => "pt",
        _ => "en",
    }
}

pub fn configure(value: &str) -> &'static str {
    let language = resolve_language(value, &|k| std::env::var(k).ok());
    let catalog: HashMap<String, String> = serde_json::from_str(source(language)).unwrap_or_default();
    *CATALOG.write().unwrap() = Some((language.to_string(), catalog));
    language
}

pub fn language() -> String {
    CATALOG.read().unwrap().as_ref().map(|(l, _)| l.clone()).unwrap_or_else(|| "es".into())
}

fn lookup(message: &str) -> Option<String> {
    CATALOG.read().unwrap().as_ref().and_then(|(_, c)| c.get(message).cloned())
}

pub fn t(message: &str) -> String {
    lookup(message).unwrap_or_else(|| message.to_string())
}

/// Translate and fill `{name}` placeholders.
pub fn tf(message: &str, values: &[(&str, &str)]) -> String {
    fill(&t(message), values)
}

pub fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut result = template.to_string();
    for (name, value) in values {
        result = result.replace(&format!("{{{name}}}"), value);
    }
    result
}

enum Part<'a> {
    Literal(&'a str),
    Field(&'a str),
}

fn parts(template: &str) -> Vec<Part<'_>> {
    let mut result = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let Some(len) = rest[start..].find('}') else { break };
        let name = &rest[start + 1..start + len];
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            break;
        }
        if start > 0 {
            result.push(Part::Literal(&rest[..start]));
        }
        result.push(Part::Field(name));
        rest = &rest[start + len + 1..];
    }
    if !rest.is_empty() {
        result.push(Part::Literal(rest));
    }
    result
}

fn matches<'a>(parts: &[Part<'_>], text: &'a str, captured: &mut Vec<(String, &'a str)>) -> bool {
    match parts.first() {
        None => text.is_empty(),
        Some(Part::Literal(lit)) => text.strip_prefix(lit).is_some_and(|rest| matches(&parts[1..], rest, captured)),
        Some(Part::Field(name)) => {
            // Shortest non-empty match first, like the original non-greedy pattern.
            for (index, _) in text.char_indices().skip(1).chain(std::iter::once((text.len(), ' '))) {
                captured.push((name.to_string(), &text[..index]));
                if matches(&parts[1..], &text[index..], captured) {
                    return true;
                }
                captured.pop();
            }
            false
        }
    }
}

/// Translate supervisor and error messages whose values arrive at runtime.
pub fn localize(message: &str) -> String {
    if let Some(found) = lookup(message) {
        return found;
    }
    let guard = CATALOG.read().unwrap();
    let Some((_, catalog)) = guard.as_ref() else { return message.to_string() };
    for (template, translated) in catalog {
        let pieces = parts(template);
        if !pieces.iter().any(|p| matches!(p, Part::Field(_))) {
            continue;
        }
        let mut captured = Vec::new();
        if matches(&pieces, message, &mut captured) {
            let values: Vec<(&str, &str)> = captured.iter().map(|(k, v)| (k.as_str(), *v)).collect();
            return fill(translated, &values);
        }
    }
    message.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_system_language() {
        let env = |k: &str| (k == "LANG").then(|| "pt_BR.UTF-8".to_string());
        assert_eq!(resolve_language("auto", &env), "pt");
        assert_eq!(resolve_language("auto", &|_| None), "en");
        assert_eq!(resolve_language("de", &|_| None), "en");
        assert_eq!(resolve_language("fr-CA", &|_| None), "fr");
    }

    #[test]
    fn catalogs_share_keys_and_placeholders() {
        let base: HashMap<String, String> = serde_json::from_str(source("es")).unwrap();
        for language in ["en", "fr", "pt"] {
            let other: HashMap<String, String> = serde_json::from_str(source(language)).unwrap();
            let mut missing: Vec<_> = base.keys().filter(|k| !other.contains_key(*k)).collect();
            missing.sort();
            assert!(missing.is_empty(), "{language} lacks {missing:?}");
            for (key, value) in &other {
                let fields = |s: &str| {
                    let mut f: Vec<String> = parts(s).iter().filter_map(|p| match p { Part::Field(n) => Some(n.to_string()), _ => None }).collect();
                    f.sort();
                    f
                };
                assert_eq!(fields(key), fields(value), "{language}: {key}");
            }
        }
    }

    #[test]
    fn localizes_runtime_templates() {
        configure("en");
        assert_eq!(localize("Tipo de proyecto no compatible: application"), "Unsupported project type: application");
        assert_eq!(tf("{count} fondos", &[("count", "3")]), "3 wallpapers");
        assert_eq!(localize("texto sin traducir"), "texto sin traducir");
    }
}
