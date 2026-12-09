use anyhow::Result;
use chrono::{DateTime, LocalResult, NaiveDateTime, Utc};
use chrono_tz::Tz;

/// Keep ordinary historic names readable. Encode any ambiguous name, including
/// delimiters, whitespace and non-ASCII bytes, injectively instead of collapsing it.
fn encode_component(part: &str) -> String {
    let ordinary = !part.is_empty()
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && !part.contains("__")
        && !part.contains("--")
        && !part.starts_with('_')
        && !part.ends_with('_');
    if ordinary {
        part.to_string()
    } else {
        format!("~{}", hex::encode(part.as_bytes()))
    }
}

fn decode_component(part: &str) -> Option<String> {
    match part.strip_prefix('~') {
        Some(encoded) => String::from_utf8(hex::decode(encoded).ok()?).ok(),
        None => Some(part.to_string()),
    }
}

pub fn unique_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| anyhow::anyhow!("failed to generate unique backup id: {e}"))?;
    Ok(hex::encode(bytes))
}

/// UTC makes timestamps unambiguous across hosts and DST; a random ID prevents
/// same-instant/same-minute concurrent snapshots from sharing a key.
pub fn object_name(server: &str, chain: &[String], ext: &str) -> Result<String> {
    anyhow::ensure!(
        !server.is_empty() && !ext.is_empty() && chain.iter().all(|p| !p.is_empty()),
        "server, chain levels and extension must not be empty"
    );
    let stamp = Utc::now().format("%Y-%m-%d-%H%M%S-%9f-UTC");
    let parts: Vec<_> = std::iter::once(server)
        .chain(chain.iter().map(String::as_str))
        .map(encode_component)
        .collect();
    let key = format!(
        "{}--{}-{}.{}",
        parts.join("__"),
        stamp,
        unique_token()?,
        encode_component(ext)
    );
    anyhow::ensure!(
        key.len() <= 1024,
        "backup object key is longer than S3 permits"
    );
    Ok(key)
}

pub fn archive_filename(server: &str, chain: &[String]) -> Result<String> {
    object_name(server, chain, "zip")
}

pub struct ParsedName {
    /// Storage-safe components. Decode only for display/config, not local paths.
    pub server: String,
    pub chain: Vec<String>,
    pub timestamp: String,
    pub ext: String,
}

fn current_time(timestamp: &str) -> Option<DateTime<Utc>> {
    let (stamp, nonce) = timestamp.rsplit_once("-UTC-")?;
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d-%H%M%S-%9f")
        .ok()
        .map(|t| t.and_utc())
}

impl ParsedName {
    pub fn is_current_format(&self) -> bool {
        current_time(&self.timestamp).is_some()
    }

    pub fn logical_chain(&self) -> Vec<String> {
        self.chain
            .iter()
            .map(|part| self.display_component(part))
            .collect()
    }

    pub fn display_component(&self, part: &str) -> String {
        if self.is_current_format() {
            decode_component(part).unwrap_or_else(|| part.to_string())
        } else {
            part.to_string()
        }
    }

    pub fn matches_server(&self, server: &str) -> bool {
        self.server
            == if self.is_current_format() {
                encode_component(server)
            } else {
                server.to_string()
            }
    }

    /// Legacy sanitization was lossy. A legacy name with a '-' or '_' could
    /// have originated from a different logical name; never guess for deletion.
    pub fn legacy_identity_unambiguous(&self) -> bool {
        std::iter::once(self.server.as_str())
            .chain(self.chain.iter().map(String::as_str))
            .chain(std::iter::once(self.ext.as_str()))
            .all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric()))
    }

    /// Current keys carry absolute UTC. Historic keys carry a configured local
    /// zone and abbreviation; refuse arbitrary folds/mismatched abbreviations.
    pub fn time(&self, tz: Tz) -> Option<DateTime<Utc>> {
        if let Some(t) = current_time(&self.timestamp) {
            return Some(t);
        }
        let local = self.timestamp.get(..15)?;
        if self.timestamp.get(15..16)? != "-" {
            return None;
        }
        let abbr = self.timestamp.get(16..)?;
        let naive = NaiveDateTime::parse_from_str(local, "%Y-%m-%d-%H%M").ok()?;
        let matches =
            |t: DateTime<Tz>| (t.format("%Z").to_string() == abbr).then(|| t.with_timezone(&Utc));
        match naive.and_local_timezone(tz) {
            LocalResult::Single(t) => matches(t),
            LocalResult::Ambiguous(a, b) => match (matches(a), matches(b)) {
                (Some(t), None) | (None, Some(t)) => Some(t),
                _ => None,
            },
            LocalResult::None => None,
        }
    }
}

pub fn parse_archive_filename(filename: &str) -> Option<ParsedName> {
    // The first delimiter is the identity/timestamp boundary. Historic
    // timezone abbreviations may themselves contain a minus sign.
    let (chain_part, rest) = filename.split_once("--")?;
    let (timestamp, ext) = rest.split_once('.')?;
    let mut parts = chain_part.split("__").map(str::to_string);
    let server = parts.next()?;
    let chain: Vec<_> = parts.collect();
    if server.is_empty()
        || ext.is_empty()
        || timestamp.is_empty()
        || chain.iter().any(String::is_empty)
    {
        return None;
    }
    let parsed = ParsedName {
        server,
        chain,
        timestamp: timestamp.to_string(),
        ext: ext.to_string(),
    };
    if parsed.is_current_format() {
        let canonical = std::iter::once(parsed.server.as_str())
            .chain(parsed.chain.iter().map(String::as_str))
            .chain(std::iter::once(parsed.ext.as_str()))
            .all(|p| {
                decode_component(p)
                    .is_some_and(|decoded| !decoded.is_empty() && encode_component(&decoded) == p)
            });
        if !canonical {
            return None;
        }
    }
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let name = archive_filename(
            "server1",
            &["project1".to_string(), "sub-project-a".to_string()],
        )
        .unwrap();
        let parsed = parse_archive_filename(&name).unwrap();
        assert_eq!(parsed.server, "server1");
        assert_eq!(parsed.chain, vec!["project1", "sub-project-a"]);
        assert_eq!(parsed.ext, "zip");
        assert!(parsed.time(chrono_tz::Europe::Helsinki).is_some());
    }

    #[test]
    fn stream_objects_keep_their_extension() {
        let name = object_name("server1", &["dropcat-db".to_string()], "dump").unwrap();
        let parsed = parse_archive_filename(&name).unwrap();
        assert_eq!(parsed.chain, vec!["dropcat-db"]);
        assert_eq!(parsed.ext, "dump");
        let fixed = parse_archive_filename("server1__srv--2026-07-19-1657-MSK.zip").unwrap();
        let t = fixed.time(chrono_tz::Europe::Moscow).unwrap();
        assert_eq!(t.to_rfc3339(), "2026-07-19T13:57:00+00:00");
    }
}

#[cfg(test)]
mod reliability_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn repeated_snapshots_do_not_reuse_a_key() {
        let keys: HashSet<_> = (0..64)
            .map(|_| archive_filename("fixture-host", &[]).unwrap())
            .collect();
        assert_eq!(
            keys.len(),
            64,
            "same-minute archives must have distinct keys"
        );
    }

    #[test]
    fn distinct_names_do_not_collapse() {
        let a = object_name("site.one", &["daily dump".into()], "dump").unwrap();
        let b = object_name("site-one", &["daily-dump".into()], "dump").unwrap();
        let pa = parse_archive_filename(&a).unwrap();
        let pb = parse_archive_filename(&b).unwrap();
        assert_ne!(
            (pa.server, pa.chain),
            (pb.server, pb.chain),
            "distinct logical owners must not share retention identity"
        );
    }

    #[test]
    fn newly_generated_timestamp_is_zone_independent() {
        let key = archive_filename("fixture", &[]).unwrap();
        let p = parse_archive_filename(&key).unwrap();
        assert_eq!(
            p.time(chrono_tz::Europe::Moscow),
            p.time(chrono_tz::America::New_York)
        );
        assert!(p.time(chrono_tz::UTC).is_some());
    }

    #[test]
    fn legacy_dst_fold_uses_only_matching_timezone_abbreviation() {
        let earlier = parse_archive_filename("fixture--2026-10-25-0330-EEST.zip").unwrap();
        let later = parse_archive_filename("fixture--2026-10-25-0330-EET.zip").unwrap();
        let zone = chrono_tz::Europe::Helsinki;
        assert_eq!(
            (later.time(zone).unwrap() - earlier.time(zone).unwrap()).num_hours(),
            1
        );
        assert!(earlier.time(chrono_tz::UTC).is_none());
    }

    #[test]
    fn encoded_unicode_and_dotted_names_preserve_logical_identity() {
        let chain = vec!["daily archive".to_string(), "日本語".to_string()];
        let key = object_name("site.one", &chain, "tar.gz").unwrap();
        let p = parse_archive_filename(&key).unwrap();
        assert!(p.matches_server("site.one"));
        assert!(!p.matches_server("site-one"));
        assert_eq!(p.display_component(&p.server), "site.one");
        assert_eq!(p.logical_chain(), chain);
        assert_eq!(p.display_component(&p.ext), "tar.gz");
    }
}
