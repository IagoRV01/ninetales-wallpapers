//! Steam KeyValues (VDF/ACF) reader. Strings are data; nothing is evaluated.

use anyhow::{bail, Result};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq)]
pub enum Vdf {
    Str(String),
    Map(BTreeMap<String, Vdf>),
}

impl Vdf {
    pub fn get(&self, key: &str) -> Option<&Vdf> {
        match self {
            Vdf::Map(map) => map.get(key),
            Vdf::Str(_) => None,
        }
    }

    /// Case-insensitive lookup, as Steam itself treats most configuration keys.
    pub fn get_ci(&self, key: &str) -> Option<&Vdf> {
        match self {
            Vdf::Map(map) => map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v),
            Vdf::Str(_) => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Vdf::Str(s) => Some(s),
            Vdf::Map(_) => None,
        }
    }

    pub fn map(&self) -> Option<&BTreeMap<String, Vdf>> {
        match self {
            Vdf::Map(m) => Some(m),
            Vdf::Str(_) => None,
        }
    }

    pub fn path(&self, keys: &[&str]) -> Option<&Vdf> {
        keys.iter().try_fold(self, |node, key| node.get(key))
    }
}

enum Token {
    Open,
    Close,
    Text(String),
}

fn tokenize(text: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => tokens.push(Token::Open),
            '}' => tokens.push(Token::Close),
            '"' => {
                let mut value = String::new();
                loop {
                    match chars.next() {
                        Some('\\') => match chars.next() {
                            Some('"') => value.push('"'),
                            Some('\\') => value.push('\\'),
                            Some(other) => {
                                value.push('\\');
                                value.push(other);
                            }
                            None => bail!("KeyValues no válido"),
                        },
                        Some('"') => break,
                        Some(other) => value.push(other),
                        None => bail!("KeyValues no válido"),
                    }
                }
                tokens.push(Token::Text(value));
            }
            '/' if chars.peek() == Some(&'/') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
            }
            c if c.is_whitespace() => {}
            _ => {
                // Unquoted tokens (rare) end at whitespace or braces.
                let mut value = String::from(c);
                while let Some(&next) = chars.peek() {
                    if next.is_whitespace() || next == '{' || next == '}' || next == '"' {
                        break;
                    }
                    value.push(next);
                    chars.next();
                }
                tokens.push(Token::Text(value));
            }
        }
    }
    Ok(tokens)
}

pub fn parse(text: &str) -> Result<Vdf> {
    let tokens = tokenize(text)?;
    let mut index = 0;
    let root = object(&tokens, &mut index, false)?;
    Ok(Vdf::Map(root))
}

fn object(tokens: &[Token], index: &mut usize, nested: bool) -> Result<BTreeMap<String, Vdf>> {
    let mut result = BTreeMap::new();
    while *index < tokens.len() {
        let token = &tokens[*index];
        *index += 1;
        let key = match token {
            Token::Close if nested => return Ok(result),
            Token::Close => bail!("Llave inesperada"),
            Token::Open => bail!("KeyValues no válido"),
            Token::Text(key) => key.clone(),
        };
        let Some(value) = tokens.get(*index) else { bail!("Falta un valor") };
        *index += 1;
        let value = match value {
            Token::Open => Vdf::Map(object(tokens, index, true)?),
            Token::Text(text) => Vdf::Str(text.clone()),
            Token::Close => bail!("Falta un valor"),
        };
        result.insert(key, value);
    }
    if nested {
        bail!("Falta cerrar una llave");
    }
    Ok(result)
}

pub fn parse_file(path: &std::path::Path) -> Result<Vdf> {
    parse(&std::fs::read_to_string(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_values_and_escapes() {
        let data = r#"
            "libraryfolders" // comment
            {
                "0" { "path" "/home/u/.local/share/Steam" "label" "" }
                "1" { "path" "/mnt/Games \"SSD\"" }
            }"#;
        let vdf = parse(data).unwrap();
        assert_eq!(vdf.path(&["libraryfolders", "1", "path"]).unwrap().str(), Some("/mnt/Games \"SSD\""));
        assert_eq!(vdf.path(&["libraryfolders", "0", "label"]).unwrap().str(), Some(""));
    }

    #[test]
    fn rejects_unbalanced_braces() {
        assert!(parse(r#""a" { "b" "c" "#).is_err());
        assert!(parse(r#""a" "b" }"#).is_err());
        assert!(parse(r#""a""#).is_err());
    }

    #[test]
    fn case_insensitive_lookup() {
        let vdf = parse(r#""Software" { "Valve" { "Steam" { "Apps" { "431960" { "LaunchOptions" "x" } } } } }"#).unwrap();
        let mut node = &vdf;
        for key in ["software", "valve", "steam", "apps", "431960"] {
            node = node.get_ci(key).unwrap();
        }
        assert_eq!(node.get("LaunchOptions").unwrap().str(), Some("x"));
    }
}
