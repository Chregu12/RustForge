//! Regex validation

use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashMap;
use std::sync::Mutex;

static REGEX_CACHE: Lazy<Mutex<HashMap<String, Regex>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Validate string against regex pattern
pub fn validate_regex(value: &str, pattern: &str) -> bool {
    // Match outside the lock. Invalid expressions must never accept an empty input.
    let cached = REGEX_CACHE.lock().unwrap().get(pattern).cloned();
    let regex = match cached {
        Some(regex) => regex,
        None => {
            let Ok(regex) = Regex::new(pattern) else {
                return false;
            };
            let mut cache = REGEX_CACHE.lock().unwrap();
            if cache.len() < 256 {
                cache.insert(pattern.to_string(), regex.clone());
            }
            regex
        }
    };
    regex.is_match(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_regex_validation() {
        assert!(!validate_regex("", "["));
        assert!(validate_regex("abc123", r"^[a-z]+\d+$"));
        assert!(!validate_regex("123abc", r"^[a-z]+\d+$"));
        assert!(validate_regex("hello", r"^h.*o$"));
    }
}
