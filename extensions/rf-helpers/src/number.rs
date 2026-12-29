//! Immutable, locale-aware presentation helpers. Amounts passed to
//! `currency_minor` stay integers all the way to the output string.
use num2words::{Lang, Num2Words};
use num_format::{Locale, ToFormattedString};
use std::{fmt, num::NonZeroUsize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberError {
    Locale,
    Currency,
    Invalid,
    Overflow,
    Precision,
    Spelling,
}
impl fmt::Display for NumberError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Locale => "unknown numeric locale",
            Self::Currency => "expected a three-letter currency code",
            Self::Invalid => "invalid number or grouping",
            Self::Overflow => "number out of range",
            Self::Precision => "at most 18 decimal places are supported",
            Self::Spelling => "number spelling is unavailable for this language or value",
        })
    }
}
impl std::error::Error for NumberError {}
type Result<T> = std::result::Result<T, NumberError>;

#[derive(Clone, Debug)]
pub struct Number {
    locale: Locale,
    currency: String,
}
impl Default for Number {
    fn default() -> Self {
        Self {
            locale: Locale::en,
            currency: "USD".to_owned(),
        }
    }
}
impl Number {
    pub fn for_locale(name: &str) -> Result<Self> {
        Self::default().with_locale(name)
    }
    pub fn with_locale(&self, locale: &str) -> Result<Self> {
        let normalized = locale.replace('_', "-");
        let name = match normalized.as_str() {
            "de-DE" => "de",
            "en-US" => "en",
            "fr-FR" => "fr",
            "it-IT" => "it",
            "es-ES" => "es",
            other => other,
        };
        Ok(Self {
            locale: Locale::from_name(name).map_err(|_| NumberError::Locale)?,
            currency: self.currency.clone(),
        })
    }
    pub fn with_currency(&self, code: &str) -> Result<Self> {
        if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(NumberError::Currency);
        }
        Ok(Self {
            currency: code.to_ascii_uppercase(),
            ..self.clone()
        })
    }
    pub fn default_locale(&self) -> &str {
        self.locale.name()
    }
    pub fn default_currency(&self) -> &str {
        &self.currency
    }
    /// Change the default on this formatter only. Validation is atomic.
    pub fn use_locale(&mut self, locale: &str) -> Result<&mut Self> {
        *self = self.with_locale(locale)?;
        Ok(self)
    }
    /// Change the ISO currency used by this formatter and its future clones.
    pub fn use_currency(&mut self, code: &str) -> Result<&mut Self> {
        *self = self.with_currency(code)?;
        Ok(self)
    }
    pub fn integer(&self, value: i64) -> String {
        value.to_formatted_string(&self.locale)
    }
    fn formatted(&self, negative: bool, integer: u128, fraction: &str) -> String {
        let mut text = integer.to_formatted_string(&self.locale);
        if negative {
            text.insert_str(0, self.locale.minus_sign());
        }
        if !fraction.is_empty() {
            text.push_str(self.locale.decimal());
            text.push_str(fraction);
        }
        text
    }
    pub fn format(&self, number: f64, precision: u8) -> Result<String> {
        if !number.is_finite() {
            return Err(NumberError::Invalid);
        }
        if precision > 18 {
            return Err(NumberError::Precision);
        }
        let raw = format!("{:.*}", precision as usize, number.abs());
        let (whole, decimal) = raw.split_once('.').unwrap_or((&raw, ""));
        Ok(self.formatted(
            number < 0.0,
            whole.parse().map_err(|_| NumberError::Overflow)?,
            decimal,
        ))
    }
    fn normalized(&self, raw: &str) -> Result<String> {
        let input = raw.trim();
        let (sign, input) = if let Some(s) = input.strip_prefix(self.locale.minus_sign()) {
            ("-", s)
        } else {
            (
                "",
                input.strip_prefix(self.locale.plus_sign()).unwrap_or(input),
            )
        };
        let (whole, fraction) = match input.split_once(self.locale.decimal()) {
            Some((_, "")) => return Err(NumberError::Invalid),
            Some((whole, frac)) => (whole, frac),
            None => (input, ""),
        };
        let group = self.locale.separator();
        let digits = whole.replace(group, "");
        if digits.is_empty()
            || !digits
                .bytes()
                .chain(fraction.bytes())
                .all(|c| c.is_ascii_digit())
        {
            return Err(NumberError::Invalid);
        }
        if !group.is_empty() && whole.contains(group) {
            let value: u128 = digits.parse().map_err(|_| NumberError::Overflow)?;
            if value.to_formatted_string(&self.locale) != whole {
                return Err(NumberError::Invalid);
            }
        }
        if fraction.is_empty() {
            Ok(format!("{sign}{digits}"))
        } else {
            Ok(format!("{sign}{digits}.{fraction}"))
        }
    }
    pub fn parse_int(&self, raw: &str) -> Result<i64> {
        let clean = self.normalized(raw)?;
        if clean.contains('.') {
            return Err(NumberError::Invalid);
        }
        clean.parse().map_err(|_| NumberError::Overflow)
    }
    pub fn parse(&self, raw: &str) -> Result<f64> {
        self.normalized(raw)?
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .ok_or(NumberError::Overflow)
    }
    pub fn parse_float(&self, raw: &str) -> Result<f64> {
        self.parse(raw)
    }
    pub fn currency_minor(&self, minor: i64, decimal_places: u8) -> Result<String> {
        if decimal_places > 18 {
            return Err(NumberError::Precision);
        }
        let base = 10u64.pow(decimal_places.into());
        let value = minor.unsigned_abs();
        let fraction = if decimal_places == 0 {
            String::new()
        } else {
            format!("{:0width$}", value % base, width = decimal_places as usize)
        };
        let amount = self.formatted(minor < 0, (value / base).into(), &fraction);
        Ok(format!("{} {amount}", self.currency))
    }
    pub fn currency(&self, amount: f64, precision: u8) -> Result<String> {
        Ok(format!(
            "{} {}",
            self.currency,
            self.format(amount, precision)?
        ))
    }
    /// As with Laravel Number, pass the percentage itself (e.g. 12.5).
    pub fn percentage(&self, value: f64, precision: u8) -> Result<String> {
        Ok(format!("{}%", self.format(value, precision)?))
    }
    fn scale(&self, input: f64, precision: u8, base: f64, units: &[&str]) -> Result<String> {
        let mut value = input;
        let mut index = 0;
        while index + 1 < units.len() && value.abs() >= base {
            value /= base;
            index += 1;
        }
        Ok(format!(
            "{}{}",
            self.format(value, precision)?,
            units[index]
        ))
    }
    pub fn abbreviate(&self, n: f64, precision: u8) -> Result<String> {
        self.scale(n, precision, 1000.0, &["", "K", "M", "B", "T", "Q"])
    }
    pub fn for_humans(&self, n: f64, precision: u8) -> Result<String> {
        let suffixes = match self.locale.name().split('-').next().unwrap_or("en") {
            "de" => [
                "",
                " Tausend",
                " Millionen",
                " Milliarden",
                " Billionen",
                " Billiarden",
            ],
            "fr" => [
                "",
                " mille",
                " millions",
                " milliards",
                " billions",
                " billiards",
            ],
            _ => [
                "",
                " thousand",
                " million",
                " billion",
                " trillion",
                " quadrillion",
            ],
        };
        self.scale(n, precision, 1000.0, &suffixes)
    }
    pub fn file_size(&self, bytes: u64, precision: u8) -> Result<String> {
        self.scale(
            bytes as f64,
            precision,
            1024.0,
            &[" B", " KB", " MB", " GB", " TB", " PB", " EB"],
        )
    }
    pub fn trim(&self, input: &str) -> Result<String> {
        self.normalized(input)?;
        let input = input.trim();
        Ok(if input.contains(self.locale.decimal()) {
            input
                .trim_end_matches('0')
                .trim_end_matches(self.locale.decimal())
                .to_owned()
        } else {
            input.to_owned()
        })
    }
    pub fn ordinal(&self, n: i64) -> Result<String> {
        if self.locale.name().starts_with("de") {
            return Ok(format!("{n}."));
        }
        self.words(n, true, true)
    }
    pub fn spell(&self, n: i64) -> Result<String> {
        self.words(n, false, false)
    }
    pub fn spell_ordinal(&self, n: i64) -> Result<String> {
        self.words(n, true, false)
    }
    fn words(&self, n: i64, ordinal: bool, numeric: bool) -> Result<String> {
        if self.locale.name().starts_with("de") {
            let mut word = german(n.unsigned_abs());
            if ordinal {
                word = match n.unsigned_abs() {
                    1 => "erste".into(),
                    3 => "dritte".into(),
                    7 => "siebte".into(),
                    8 => "achte".into(),
                    0..20 => format!("{word}te"),
                    _ => format!("{word}ste"),
                }
            }
            if n < 0 {
                word.insert_str(0, "minus ");
            }
            return Ok(word);
        }
        let locale = self.locale.name();
        let lang = locale
            .replace('-', "_")
            .parse::<Lang>()
            .or_else(|_| locale.split('-').next().unwrap_or(locale).parse())
            .map_err(|_| NumberError::Spelling)?;
        let words = Num2Words::new(n).lang(lang);
        let words = if numeric {
            words.ordinal_num()
        } else if ordinal {
            words.ordinal()
        } else {
            words
        };
        words.to_words().map_err(|_| NumberError::Spelling)
    }
    /// Inclusive ranges starting at one, with a smaller final range if needed.
    pub fn pairs(total: usize, size: NonZeroUsize) -> impl Iterator<Item = (usize, usize)> {
        let step = size.get();
        (1..=total)
            .step_by(step)
            .map(move |start| (start, start.saturating_add(step - 1).min(total)))
    }
    pub fn clamp<T: Ord>(value: T, min: T, max: T) -> Result<T> {
        if min > max {
            Err(NumberError::Invalid)
        } else {
            Ok(value.clamp(min, max))
        }
    }
}

fn german(n: u64) -> String {
    const SMALL: [&str; 20] = [
        "null",
        "eins",
        "zwei",
        "drei",
        "vier",
        "fünf",
        "sechs",
        "sieben",
        "acht",
        "neun",
        "zehn",
        "elf",
        "zwölf",
        "dreizehn",
        "vierzehn",
        "fünfzehn",
        "sechzehn",
        "siebzehn",
        "achtzehn",
        "neunzehn",
    ];
    const TENS: [&str; 10] = [
        "", "", "zwanzig", "dreißig", "vierzig", "fünfzig", "sechzig", "siebzig", "achtzig",
        "neunzig",
    ];
    fn prefix(n: u64) -> String {
        if n == 1 {
            "ein".into()
        } else {
            german(n)
        }
    }
    match n {
        0..20 => SMALL[n as usize].into(),
        20..100 => {
            let tail = TENS[(n / 10) as usize];
            if n.is_multiple_of(10) {
                tail.into()
            } else {
                format!("{}und{tail}", prefix(n % 10))
            }
        }
        100..1_000_000 => {
            let (divisor, suffix) = if n < 1000 {
                (100, "hundert")
            } else {
                (1000, "tausend")
            };
            let mut text = format!("{}{suffix}", prefix(n / divisor));
            if !n.is_multiple_of(divisor) {
                text.push_str(&german(n % divisor));
            }
            text
        }
        _ => {
            let order = (n.ilog10() / 3).min(6);
            let divisor = 1000u64.pow(order);
            let (single, plural) = [
                ("Million", "Millionen"),
                ("Milliarde", "Milliarden"),
                ("Billion", "Billionen"),
                ("Billiarde", "Billiarden"),
                ("Trillion", "Trillionen"),
            ][order as usize - 2];
            let mut text = if n / divisor == 1 {
                format!("eine {single}")
            } else {
                format!("{} {plural}", german(n / divisor))
            };
            if !n.is_multiple_of(divisor) {
                text.push(' ');
                text.push_str(&german(n % divisor));
            }
            text
        }
    }
}
