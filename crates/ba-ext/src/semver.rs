//! Pure-Rust strict SemVer 2.0.0 parsing and range matching.

use crate::error::{ExtError, ExtErrorCode, ExtResult};
use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<String>,
}

impl SemVer {
    pub fn parse(input: &str) -> ExtResult<Self> {
        let trimmed = input.trim();
        // Strip optional +build metadata (ignored for precedence, validated non-empty).
        let main_and_pre = match trimmed.split_once('+') {
            Some((left, build)) => {
                if build.is_empty()
                    || !build.split('.').all(|id| {
                        !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
                {
                    return Err(ExtError::new(
                        ExtErrorCode::InvalidManifest,
                        format!("invalid SemVer build metadata in '{input}'"),
                    ));
                }
                left
            }
            None => trimmed,
        };
        let (core, pre) = match main_and_pre.split_once('-') {
            Some((left, pre_str)) => {
                let ids: Vec<String> = pre_str.split('.').map(String::from).collect();
                if ids.is_empty()
                    || !ids.iter().all(|id| {
                        !id.is_empty()
                            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                            && !(id.len() > 1
                                && id.starts_with('0')
                                && id.bytes().all(|b| b.is_ascii_digit()))
                    })
                {
                    return Err(ExtError::new(
                        ExtErrorCode::InvalidManifest,
                        format!("invalid SemVer prerelease in '{input}'"),
                    ));
                }
                (left, ids)
            }
            None => (main_and_pre, Vec::new()),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 {
            return Err(ExtError::new(
                ExtErrorCode::InvalidManifest,
                format!("invalid SemVer '{input}': expected MAJOR.MINOR.PATCH"),
            ));
        }
        let parse_num = |s: &str| -> ExtResult<u64> {
            if s.is_empty()
                || (s.len() > 1 && s.starts_with('0'))
                || !s.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("invalid SemVer numeric component '{s}' in '{input}'"),
                ));
            }
            s.parse::<u64>().map_err(|_| {
                ExtError::new(
                    ExtErrorCode::InvalidManifest,
                    format!("SemVer number overflow in '{input}'"),
                )
            })
        };
        Ok(Self {
            major: parse_num(parts[0])?,
            minor: parse_num(parts[1])?,
            patch: parse_num(parts[2])?,
            pre,
        })
    }

    pub fn matches_range(&self, range: &str) -> ExtResult<bool> {
        let range = range.trim();
        if range.is_empty() {
            return Err(ExtError::new(
                ExtErrorCode::InvalidManifest,
                "empty SemVer range",
            ));
        }
        for clause in range.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !self.matches_clause(clause)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn matches_clause(&self, clause: &str) -> ExtResult<bool> {
        if let Some(rest) = clause.strip_prefix('^') {
            let base = Self::parse(rest)?;
            if self < &base {
                return Ok(false);
            }
            if base.major > 0 {
                Ok(self.major == base.major)
            } else if base.minor > 0 {
                Ok(self.major == 0 && self.minor == base.minor)
            } else {
                Ok(self.major == 0 && self.minor == 0 && self.patch == base.patch)
            }
        } else if let Some(rest) = clause.strip_prefix('~') {
            let base = Self::parse(rest)?;
            Ok(self >= &base && self.major == base.major && self.minor == base.minor)
        } else if let Some(rest) = clause.strip_prefix(">=") {
            Ok(self >= &Self::parse(rest)?)
        } else if let Some(rest) = clause.strip_prefix("<=") {
            Ok(self <= &Self::parse(rest)?)
        } else if let Some(rest) = clause.strip_prefix('>') {
            Ok(self > &Self::parse(rest)?)
        } else if let Some(rest) = clause.strip_prefix('<') {
            Ok(self < &Self::parse(rest)?)
        } else if let Some(rest) = clause.strip_prefix('=') {
            Ok(self == &Self::parse(rest)?)
        } else {
            Ok(self == &Self::parse(clause)?)
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(other.pre.iter()) {
                        let ord = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(na), Ok(nb)) => na.cmp(&nb),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}
