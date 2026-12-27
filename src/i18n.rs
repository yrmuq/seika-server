#[cfg(test)]
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[cfg(test)]
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Catalog {
    pub code: String,
    pub name: String,
    pub entries: HashMap<u32, String>,
}

#[cfg(test)]
impl Catalog {
    pub fn parse(raw: &str) -> Self {
        let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        let mut code = String::from("en");
        let mut name = String::from("English");
        let mut entries = HashMap::new();

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(meta) = trimmed.strip_prefix(';') {
                if let Some((k, v)) = meta.split_once('=') {
                    match k.trim() {
                        "code" => code = v.trim().to_string(),
                        "name" => name = v.trim().to_string(),
                        _ => {}
                    }
                }
                continue;
            }
            if let Some((id_part, rest)) = trimmed.split_once('=') {
                if let Ok(id) = id_part.trim().parse::<u32>() {
                    let translated = match rest.split_once('=') {
                        Some((_orig, trans)) => trans.trim(),
                        None => rest.trim(),
                    };
                    if !translated.is_empty() {
                        entries.insert(id, translated.to_string());
                    }
                }
            }
        }

        Self {
            code,
            name,
            entries,
        }
    }

    pub fn resolve<'a>(&'a self, fallback: &'a Catalog, id: u32) -> &'a str {
        match (self.entries.get(&id), fallback.entries.get(&id)) {
            (Some(val), Some(en)) if placeholders_match(en, val) => val.as_str(),
            (Some(val), None) => val.as_str(),
            (_, Some(en)) => en.as_str(),
            (None, None) => "",
        }
    }
}

pub fn load_safe_catalog_file(dir: &Path, filename: &str) -> Option<String> {
    if filename.contains('/') || filename.contains('\\') || filename.contains("..") {
        return None;
    }
    if !filename.ends_with(".ini") {
        return None;
    }
    let path = dir.join(filename);
    let canonical_dir = fs::canonicalize(dir).ok()?;
    let canonical_file = fs::canonicalize(&path).ok()?;
    if !canonical_file.starts_with(&canonical_dir) {
        return None;
    }
    fs::read_to_string(canonical_file).ok()
}

#[cfg(test)]
fn placeholders_match(source: &str, translated: &str) -> bool {
    extract_placeholders(source) == extract_placeholders(translated)
}

#[cfg(test)]
fn extract_placeholders(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            let mut name = String::new();
            while let Some(&next) = chars.peek() {
                chars.next();
                if next == '}' {
                    break;
                }
                name.push(next);
            }
            if !name.is_empty() {
                found.push(name);
            }
        }
    }
    found.sort();
    found
}
