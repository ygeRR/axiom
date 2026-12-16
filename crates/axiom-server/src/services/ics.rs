use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedIcsEvent {
    pub ics_uid: String,
    pub title: String,
    pub start_at: String,
    pub end_at: Option<String>,
    pub all_day: bool,
    pub location: Option<String>,
    pub organizer: Option<String>,
    pub status: String,
}

fn unfold_ics_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'\r'
            && i + 2 < raw.len()
            && raw[i + 1] == b'\n'
            && (raw[i + 2] == b' ' || raw[i + 2] == b'\t')
        {
            i += 3;
            continue;
        }
        if raw[i] == b'\n'
            && i + 1 < raw.len()
            && (raw[i + 1] == b' ' || raw[i + 1] == b'\t')
        {
            i += 2;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn unescape_ics_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn split_content_line(line: &str) -> Option<(&str, &str)> {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ':' if !in_quotes => return Some((&line[..idx], &line[idx + 1..])),
            _ => {}
        }
    }
    None
}

fn parse_prop_name_and_params(head: &str) -> (String, Vec<(String, String)>) {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    for (idx, ch) in head.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&head[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&head[start..]);

    let prop_name = parts
        .first()
        .map(|s| s.trim().to_ascii_uppercase())
        .unwrap_or_default();
    let mut params = Vec::new();
    for p in parts.into_iter().skip(1) {
        if let Some((k, v)) = p.split_once('=') {
            let key = k.trim().to_ascii_uppercase();
            let val = v.trim().trim_matches('"').to_string();
            params.push((key, val));
        }
    }
    (prop_name, params)
}

fn resolve_tzid_offset_minutes(tzid: &str, fallback_offset_minutes: i32) -> i32 {
    let lower = tzid.trim().to_ascii_lowercase();
    if lower == "utc" || lower == "gmt" || lower == "etc/utc" || lower == "etc/gmt" {
        0
    } else if lower.contains("istanbul")
        || lower.contains("turkey")
        || lower.contains("moscow")
        || lower.contains("riyadh")
    {
        180
    } else if lower.contains("london") || lower.contains("dublin") || lower.contains("lisbon") {
        0
    } else if lower.contains("berlin")
        || lower.contains("paris")
        || lower.contains("amsterdam")
        || lower.contains("rome")
        || lower.contains("madrid")
        || lower.contains("zurich")
        || lower.contains("vienna")
        || lower.contains("central european")
    {
        60
    } else if lower.contains("athens")
        || lower.contains("bucharest")
        || lower.contains("helsinki")
        || lower.contains("cairo")
        || lower.contains("eastern european")
    {
        120
    } else if lower.contains("new_york") || lower.contains("eastern standard") {
        -300
    } else if lower.contains("chicago") || lower.contains("central standard") {
        -360
    } else if lower.contains("denver") || lower.contains("mountain standard") {
        -420
    } else if lower.contains("los_angeles") || lower.contains("pacific standard") {
        -480
    } else {
        fallback_offset_minutes
    }
}

fn parse_ics_datetime(
    raw_val: &str,
    params: &[(String, String)],
    fallback_offset_minutes: i32,
) -> Option<(String, bool)> {
    let val = raw_val.trim();
    if val.is_empty() {
        return None;
    }
    let is_date_param = params
        .iter()
        .any(|(k, v)| k == "VALUE" && v.eq_ignore_ascii_case("DATE"));

    if is_date_param || (val.len() == 8 && val.chars().all(|c| c.is_ascii_digit())) {
        let date_part = &val[..val.len().min(8)];
        let nd = NaiveDate::parse_from_str(date_part, "%Y%m%d").ok()?;
        return Some((format!("{}T00:00:00.000Z", nd.format("%Y-%m-%d")), true));
    }

    let is_utc = val.ends_with('Z') || val.ends_with('z');
    let clean = val.trim_end_matches(['Z', 'z']);

    let ndt = NaiveDateTime::parse_from_str(clean, "%Y%m%dT%H%M%S")
        .or_else(|_| NaiveDateTime::parse_from_str(clean, "%Y%m%dT%H%M"))
        .ok()?;

    let offset_mins = if is_utc {
        0
    } else if let Some((_, tzid)) = params.iter().find(|(k, _)| k == "TZID") {
        resolve_tzid_offset_minutes(tzid, fallback_offset_minutes)
    } else {
        fallback_offset_minutes
    }
    .clamp(-720, 840);

    let offset = FixedOffset::east_opt(offset_mins * 60)
        .unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
    let dt_utc: DateTime<Utc> = offset
        .from_local_datetime(&ndt)
        .single()
        .map(|dt| dt.with_timezone(&Utc))?;

    Some((
        dt_utc.to_rfc3339_opts(SecondsFormat::Millis, true),
        false,
    ))
}

fn format_organizer(raw_val: &str, params: &[(String, String)]) -> Option<String> {
    let addr = raw_val
        .trim()
        .strip_prefix("mailto:")
        .or_else(|| raw_val.trim().strip_prefix("MAILTO:"))
        .unwrap_or(raw_val.trim())
        .trim();
    let cn = params
        .iter()
        .find(|(k, _)| k == "CN")
        .map(|(_, v)| unescape_ics_text(v).trim().to_string())
        .filter(|s| !s.is_empty());

    match (cn, addr.is_empty()) {
        (Some(name), false) if !name.eq_ignore_ascii_case(addr) => {
            Some(format!("{name} <{addr}>"))
        }
        (Some(name), _) => Some(name),
        (None, false) => Some(addr.to_string()),
        (None, true) => None,
    }
}

pub fn parse_ics_events(raw_bytes: &[u8], fallback_offset_minutes: i32) -> Vec<ParsedIcsEvent> {
    let unfolded = unfold_ics_bytes(raw_bytes);
    let decoded = String::from_utf8_lossy(&unfolded);
    let text = decoded.trim_start_matches('\u{feff}');

    let mut calendar_method_cancel = false;
    let mut in_vevent = false;
    let mut alarm_depth = 0usize;

    let mut uid: Option<String> = None;
    let mut summary: Option<String> = None;
    let mut start_at: Option<(String, bool)> = None;
    let mut end_at: Option<String> = None;
    let mut location: Option<String> = None;
    let mut organizer: Option<String> = None;
    let mut ev_status: Option<String> = None;

    let mut events = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let Some((head, value)) = split_content_line(line) else {
            continue;
        };
        let (name, params) = parse_prop_name_and_params(head);
        let val_trimmed = value.trim();

        if name == "BEGIN" {
            if val_trimmed.eq_ignore_ascii_case("VEVENT") {
                in_vevent = true;
                alarm_depth = 0;
                uid = None;
                summary = None;
                start_at = None;
                end_at = None;
                location = None;
                organizer = None;
                ev_status = None;
            } else if in_vevent && val_trimmed.eq_ignore_ascii_case("VALARM") {
                alarm_depth += 1;
            }
            continue;
        }

        if name == "END" {
            if in_vevent && val_trimmed.eq_ignore_ascii_case("VALARM") {
                alarm_depth = alarm_depth.saturating_sub(1);
                continue;
            }
            if in_vevent && val_trimmed.eq_ignore_ascii_case("VEVENT") {
                in_vevent = false;
                if let Some((start_iso, all_day)) = start_at.take() {
                    let title = summary
                        .take()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "Meeting".to_string());
                    let ics_uid = uid
                        .take()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("synthetic:{title}:{start_iso}"));
                    let status = if calendar_method_cancel
                        || ev_status
                            .as_deref()
                            .map(|s| s.eq_ignore_ascii_case("CANCELLED"))
                            .unwrap_or(false)
                    {
                        "cancelled".to_string()
                    } else if ev_status
                        .as_deref()
                        .map(|s| s.eq_ignore_ascii_case("TENTATIVE"))
                        .unwrap_or(false)
                    {
                        "tentative".to_string()
                    } else {
                        "confirmed".to_string()
                    };
                    events.push(ParsedIcsEvent {
                        ics_uid,
                        title,
                        start_at: start_iso,
                        end_at: end_at.take(),
                        all_day,
                        location: location.take(),
                        organizer: organizer.take(),
                        status,
                    });
                }
            }
            continue;
        }

        if !in_vevent {
            if name == "METHOD" && val_trimmed.eq_ignore_ascii_case("CANCEL") {
                calendar_method_cancel = true;
            }
            continue;
        }

        if alarm_depth > 0 {
            continue;
        }

        match name.as_str() {
            "UID" => {
                uid = Some(unescape_ics_text(val_trimmed));
            }
            "SUMMARY" => {
                summary = Some(unescape_ics_text(val_trimmed));
            }
            "DTSTART" => {
                start_at = parse_ics_datetime(val_trimmed, &params, fallback_offset_minutes);
            }
            "DTEND" => {
                end_at = parse_ics_datetime(val_trimmed, &params, fallback_offset_minutes)
                    .map(|(iso, _)| iso);
            }
            "LOCATION" => {
                let loc = unescape_ics_text(val_trimmed).trim().to_string();
                if !loc.is_empty() {
                    location = Some(loc);
                }
            }
            "ORGANIZER" => {
                organizer = format_organizer(val_trimmed, &params);
            }
            "STATUS" => {
                ev_status = Some(val_trimmed.to_ascii_uppercase());
            }
            _ => {}
        }
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfolds_turkish_utf8_across_crlf_fold_and_parses_istanbul_tzid() {
        // Construct an RFC 5545 folded SUMMARY splitting mid-UTF-8 multibyte character 'ğ' (0xC4, 0x9F)
        let summary_line = "SUMMARY:Proje Değerlendirme Toplantısı";
        let g_pos = summary_line.find('ğ').expect("ğ index");
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:evt-tr-1@example.com\r\n",
        );
        // Split right after the first byte (0xC4) of 2-byte UTF-8 'ğ'
        raw.extend_from_slice(&summary_line.as_bytes()[..g_pos + 1]);
        raw.extend_from_slice(b"\r\n ");
        raw.extend_from_slice(&summary_line.as_bytes()[g_pos + 1..]);
        raw.extend_from_slice(
            b"\r\nDTSTART;TZID=Europe/Istanbul:20261207T110000\r\n\
              DTEND;TZID=Europe/Istanbul:20261207T120000\r\n\
              LOCATION:Toplant\xc4\xb1 Odas\xc4\xb1\\, Kat 3\r\n\
              ORGANIZER;CN=\"\xc3\x87a\xc4\x9fr\xc4\xb1 \xc5\x9eahin\":mailto:cagri@example.com\r\n\
              STATUS:CONFIRMED\r\n\
              BEGIN:VALARM\r\n\
              SUMMARY:Ignored Alarm Summary\r\n\
              END:VALARM\r\n\
              END:VEVENT\r\nEND:VCALENDAR\r\n",
        );

        let events = parse_ics_events(&raw, 0);
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.ics_uid, "evt-tr-1@example.com");
        assert_eq!(ev.title, "Proje Değerlendirme Toplantısı");
        assert_eq!(ev.start_at, "2026-12-07T08:00:00.000Z");
        assert_eq!(ev.end_at.as_deref(), Some("2026-12-07T09:00:00.000Z"));
        assert!(!ev.all_day);
        assert_eq!(ev.location.as_deref(), Some("Toplantı Odası, Kat 3"));
        assert_eq!(
            ev.organizer.as_deref(),
            Some("Çağrı Şahin <cagri@example.com>")
        );
        assert_eq!(ev.status, "confirmed");
    }

    #[test]
    fn handles_all_day_date_and_method_cancel() {
        let all_day_ics = b"BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            BEGIN:VEVENT\r\n\
            UID:allday-1@example.com\r\n\
            SUMMARY:Company Offsite\r\n\
            DTSTART;VALUE=DATE:20261207\r\n\
            DTEND;VALUE=DATE:20261208\r\n\
            STATUS:TENTATIVE\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        let events = parse_ics_events(all_day_ics, 180);
        assert_eq!(events.len(), 1);
        assert!(events[0].all_day);
        assert_eq!(events[0].start_at, "2026-12-07T00:00:00.000Z");
        assert_eq!(events[0].status, "tentative");

        let cancel_ics = b"BEGIN:VCALENDAR\r\n\
            VERSION:2.0\r\n\
            METHOD:CANCEL\r\n\
            BEGIN:VEVENT\r\n\
            UID:allday-1@example.com\r\n\
            SUMMARY:Company Offsite\r\n\
            DTSTART;VALUE=DATE:20261207\r\n\
            END:VEVENT\r\n\
            END:VCALENDAR\r\n";
        let cancelled = parse_ics_events(cancel_ics, 180);
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].status, "cancelled");
    }
}
