//! Syntactic validators for the four formats in the locked elicitation schema.
//! No normalization, network access, or external process is involved.
use std::net::Ipv6Addr;

pub(super) fn supported(format: &str) -> bool {
    matches!(format, "email" | "uri" | "date" | "date-time")
}
pub(super) fn valid(format: &str, value: &str) -> bool {
    match format {
        "email" => email(value),
        "uri" => uri(value),
        "date" => date(value).is_some(),
        "date-time" => timestamp(value),
        _ => false,
    }
}
fn digits(value: &[u8]) -> Option<u32> {
    value.iter().try_fold(0u32, |n, b| {
        b.is_ascii_digit().then(|| n * 10 + u32::from(b - b'0'))
    })
}
fn month_days(year: i32, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    }
}
fn date(value: &str) -> Option<(i32, u32, u32)> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = digits(&bytes[..4])? as i32;
    let month = digits(&bytes[5..7])?;
    let day = digits(&bytes[8..])?;
    (day > 0 && day <= month_days(year, month)).then_some((year, month, day))
}
fn timestamp(value: &str) -> bool {
    let b = value.as_bytes();
    if !value.is_ascii()
        || b.len() < 20
        || !matches!(b[10], b'T' | b't')
        || b[13] != b':'
        || b[16] != b':'
    {
        return false;
    }
    let Some((mut year, mut month, mut day)) = date(&value[..10]) else {
        return false;
    };
    let (Some(hour), Some(minute), Some(second)) =
        (digits(&b[11..13]), digits(&b[14..16]), digits(&b[17..19]))
    else {
        return false;
    };
    if hour > 23 || minute > 59 || second > 60 {
        return false;
    }
    let mut i = 19;
    if b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    let offset = match b.get(i) {
        Some(b'Z' | b'z') if i + 1 == b.len() => 0,
        Some(sign @ (b'+' | b'-')) if i + 6 == b.len() && b[i + 3] == b':' => {
            let (Some(h), Some(m)) = (digits(&b[i + 1..i + 3]), digits(&b[i + 4..])) else {
                return false;
            };
            if h > 23 || m > 59 {
                return false;
            }
            (h as i32 * 60 + m as i32) * if *sign == b'+' { 1 } else { -1 }
        }
        _ => return false,
    };
    if second != 60 {
        return true;
    }
    // Syntactic leap-second boundary only: UTC end of a month. No IERS lookup.
    let utc_minute = hour as i32 * 60 + minute as i32 - offset;
    if utc_minute.rem_euclid(1440) != 1439 {
        return false;
    }
    if utc_minute < 0 {
        if day > 1 {
            day -= 1;
        } else {
            if month == 1 {
                year -= 1;
                month = 12;
            } else {
                month -= 1;
            }
            day = month_days(year, month);
        }
    } else if utc_minute >= 1440 {
        if day < month_days(year, month) {
            day += 1;
        } else {
            day = 1;
            if month == 12 {
                year += 1;
                month = 1;
            } else {
                month += 1;
            }
        }
    }
    day == month_days(year, month)
}
fn atom(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b)
}
fn ipv4(value: &str) -> bool {
    let mut count = 0;
    for octet in value.split('.') {
        if octet.is_empty() || octet.len() > 3 || digits(octet.as_bytes()).is_none_or(|n| n > 255) {
            return false;
        }
        count += 1;
    }
    count == 4
}
fn email(value: &str) -> bool {
    if !value.is_ascii() {
        return false;
    }
    let b = value.as_bytes();
    let domain = if b.first() == Some(&b'"') {
        let mut i = 1;
        loop {
            match b.get(i).copied() {
                Some(b'"') => {
                    i += 1;
                    break;
                }
                Some(b'\\') => {
                    i += 1;
                    if !b.get(i).is_some_and(|b| (32..=126).contains(b)) {
                        return false;
                    }
                    i += 1;
                }
                Some(c)
                    if c == 32 || c == 33 || (35..=91).contains(&c) || (93..=126).contains(&c) =>
                {
                    i += 1
                }
                _ => return false,
            }
        }
        if b.get(i) != Some(&b'@') {
            return false;
        }
        &value[i + 1..]
    } else {
        let Some((local, domain)) = value.split_once('@') else {
            return false;
        };
        if !local
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(atom))
        {
            return false;
        }
        domain
    };
    if let Some(literal) = domain.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if literal
            .get(..5)
            .is_some_and(|tag| tag.eq_ignore_ascii_case("IPv6:"))
        {
            return literal[5..].parse::<Ipv6Addr>().is_ok();
        }
        if ipv4(literal) {
            return true;
        }
        // RFC5321 General-address-literal syntax. Registry membership is not resolved.
        let Some((tag, content)) = literal.split_once(':') else {
            return false;
        };
        return domain_label(tag)
            && !content.is_empty()
            && content
                .bytes()
                .all(|b| (33..=90).contains(&b) || (94..=126).contains(&b));
    }
    !domain.is_empty() && domain.split('.').all(domain_label)
}
fn domain_label(label: &str) -> bool {
    label
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && label
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~".contains(&b)
}
fn subdelim(b: u8) -> bool {
    b"!$&'()*+,;=".contains(&b)
}
fn component(value: &str, extra: &[u8]) -> bool {
    let b = value.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit() {
                return false;
            }
            i += 3;
        } else if unreserved(b[i]) || subdelim(b[i]) || extra.contains(&b[i]) {
            i += 1;
        } else {
            return false;
        }
    }
    true
}
fn ip_literal(value: &str) -> bool {
    if value.parse::<Ipv6Addr>().is_ok() {
        return true;
    }
    let Some(future) = value.strip_prefix('v').or_else(|| value.strip_prefix('V')) else {
        return false;
    };
    let Some((version, address)) = future.split_once('.') else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_hexdigit())
        && !address.is_empty()
        && address
            .bytes()
            .all(|b| unreserved(b) || subdelim(b) || b == b':')
}
fn authority(value: &str) -> bool {
    let host_port = if let Some((userinfo, host)) = value.rsplit_once('@') {
        if !component(userinfo, b":") {
            return false;
        }
        host
    } else {
        value
    };
    if let Some(literal) = host_port.strip_prefix('[') {
        let Some((host, tail)) = literal.split_once(']') else {
            return false;
        };
        return ip_literal(host)
            && (tail.is_empty()
                || tail
                    .strip_prefix(':')
                    .is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit())));
    }
    let (host, port) = host_port
        .split_once(':')
        .map_or((host_port, None), |(h, p)| (h, Some(p)));
    component(host, b"") && port.is_none_or(|p| p.bytes().all(|b| b.is_ascii_digit()))
}
fn uri(value: &str) -> bool {
    if !value.is_ascii() {
        return false;
    }
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    if !scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    {
        return false;
    }
    let (rest, fragment) = rest
        .split_once('#')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    if fragment.is_some_and(|f| !component(f, b":@/?")) {
        return false;
    }
    let (hier, query) = rest
        .split_once('?')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    if query.is_some_and(|q| !component(q, b":@/?")) {
        return false;
    }
    if let Some(auth_path) = hier.strip_prefix("//") {
        let (auth, path) = auth_path
            .split_once('/')
            .map_or((auth_path, ""), |(a, p)| (a, p));
        authority(auth) && component(path, b":@/")
    } else {
        component(hier, b":@/")
    }
}

#[cfg(test)]
mod tests {
    use super::super::FormSchema;
    // JSON-Schema-Test-Suite (MIT), optional draft2020-12 format cases.
    // Exact upstream blob hashes and scope are recorded in task-23-formats-report.md.
    #[test]
    fn rfc_edges_preserve_valid_mailboxes_uris_and_offset_leap_boundaries() {
        for (format, value, expected) in [
            ("email", "user@[tag:opaque]", true),
            ("email", "\"\\@\"@singlelabel", true),
            ("email", "user+tag@localhost", true),
            ("email", "Name <user@example.com>", false),
            ("uri", "x://[vF.a:b]/p?x=/?:@#f/?", true),
            ("uri", "file:///tmp/test", true),
            ("uri", "urn:example:a%20b", true),
            ("uri", "https://host/%ZZ", false),
            ("uri", "https://host/a b", false),
            ("date", "0000-02-29", true),
            ("date-time", "2017-01-01T00:59:60+01:00", true),
            ("date-time", "2016-12-31T22:59:60-01:00", true),
            ("date-time", "2016-12-31T23:59:60-01:00", false),
            ("date-time", "2016-12-30T23:59:60Z", false),
            (
                "date-time",
                "2024-02-29T12:00:00.123456789123456789-00:00",
                true,
            ),
            ("date-time", "2024-02-29 12:00:00Z", false),
        ] {
            assert_eq!(super::valid(format, value), expected, "{format} RFC edge");
        }
    }
    #[test]
    fn format_does_not_coerce_types_or_bypass_other_constraints() {
        let schema = FormSchema::new(serde_json::json!({"type":"object","properties":{"value":{"type":"string","format":"date","enum":["2024-02-29"]}},"required":["value"]})).unwrap();
        for answer in [
            serde_json::json!({}),
            serde_json::json!({"value":20240229}),
            serde_json::json!({"value":"2024-03-01"}),
            serde_json::json!({"value":"2024-02-29","extra":true}),
        ] {
            assert!(schema.validate(&answer).is_err());
        }
        assert!(schema
            .validate(&serde_json::json!({"value":"2024-02-29"}))
            .is_ok());
        for format in [
            serde_json::json!("unknown"),
            serde_json::json!(true),
            serde_json::json!({}),
        ] {
            assert!(FormSchema::new(serde_json::json!({"type":"object","properties":{"value":{"type":"string","format":format}}})).is_err());
        }
        assert!(FormSchema::new(serde_json::json!({"type":"object","properties":{"value":{"type":"string","format":null}}})).is_ok());
        assert!(FormSchema::new(serde_json::json!({"type":"object","properties":{"value":{"type":"string","format":"date","unknownConstraint":true}}})).is_err());
    }
    #[test]
    fn official_string_format_answers_and_defaults() {
        let corpora = [
            (
                "email",
                include_str!("../../tests/fixtures/interaction-formats/email.json"),
            ),
            (
                "uri",
                include_str!("../../tests/fixtures/interaction-formats/uri.json"),
            ),
            (
                "date",
                include_str!("../../tests/fixtures/interaction-formats/date.json"),
            ),
            (
                "date-time",
                include_str!("../../tests/fixtures/interaction-formats/date-time.json"),
            ),
        ];
        let mut string_cases = 0;
        for (format, source) in corpora {
            let groups: serde_json::Value = serde_json::from_str(source).unwrap();
            let schema = FormSchema::new(serde_json::json!({"type":"object","properties":{"value":{"type":"string","format":format}}})).unwrap();
            for case in groups
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|group| group["tests"].as_array().unwrap())
            {
                // Standalone JSON Schema format ignores non-strings; elicitation has an
                // explicit string type. Run only the applicable upstream string cases.
                let Some(data) = case["data"].as_str() else {
                    continue;
                };
                let expected = case["valid"].as_bool().unwrap();
                let description = case["description"].as_str().unwrap();
                assert_eq!(
                    schema.validate(&serde_json::json!({"value":data})).is_ok(),
                    expected,
                    "{format}: {description}"
                );
                assert_eq!(FormSchema::new(serde_json::json!({"type":"object","properties":{"value":{"type":"string","format":format,"default":data}}})).is_ok(), expected, "default {format}: {description}");
                string_cases += 1;
            }
        }
        assert_eq!(string_cases, 222);
    }
}
