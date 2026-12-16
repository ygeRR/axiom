use unicode_normalization::UnicodeNormalization;

/// Turkish & Latin diacritic-insensitive search folding.
/// Maps Turkish `İ/I/ı/i -> i`, `Ş/ş -> s`, `Ğ/ğ -> g`, `Ü/ü -> u`, `Ö/ö -> o`, `Ç/ç -> c`,
/// lowercases remaining characters, decomposes via NFD, and strips combining diacritical marks.
pub fn fold_for_search(input: &str) -> String {
    let mut mapped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            'İ' | 'I' | 'ı' | 'i' => mapped.push('i'),
            'Ş' | 'ş' => mapped.push('s'),
            'Ğ' | 'ğ' => mapped.push('g'),
            'Ü' | 'ü' => mapped.push('u'),
            'Ö' | 'ö' => mapped.push('o'),
            'Ç' | 'ç' => mapped.push('c'),
            other => {
                for lc in other.to_lowercase() {
                    mapped.push(lc);
                }
            }
        }
    }

    mapped
        .nfd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .collect()
}

/// Safely truncates a UTF-8 string to at most `max_chars` Unicode scalar values
/// without ever splitting a multi-byte character boundary.
pub fn truncate_utf8_safe(input: &str, max_chars: usize) -> &str {
    input
        .char_indices()
        .nth(max_chars)
        .map(|(byte_idx, _)| &input[..byte_idx])
        .unwrap_or(input)
}

/// Repeatedly strips common reply/forward prefixes (`Re:`, `Fwd:`, `Fw:`, `Ynt:`, `İlt:`, `Sv:`, `Aw:`)
/// and collapses whitespace for thread grouping fallback.
pub fn normalize_subject_for_thread(subject: &str) -> String {
    let mut cur = subject.trim().to_string();
    loop {
        let lower = fold_for_search(&cur);
        let prefix_len = ["re:", "fwd:", "fw:", "ynt:", "ilt:", "sv:", "aw:"]
            .iter()
            .find_map(|pfx| {
                if lower.starts_with(pfx) {
                    // Find matching char count in original string
                    let pfx_chars = pfx.chars().count();
                    cur.char_indices().nth(pfx_chars).map(|(idx, _)| idx).or(Some(cur.len()))
                } else {
                    None
                }
            });

        if let Some(byte_idx) = prefix_len {
            cur = cur[byte_idx..].trim_start().to_string();
        } else {
            break;
        }
    }

    cur.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_for_search_handles_turkish_and_diacritics() {
        assert_eq!(
            fold_for_search("Tüzük_İmza_Sirküleri_Şirket_ĞÜÖÇ_ı"),
            "tuzuk_imza_sirkuleri_sirket_guoc_i"
        );
        assert_eq!(fold_for_search("İstanbul Şubesi Ödeme"), "istanbul subesi odeme");
        assert_eq!(fold_for_search("CAFÉ naïve résumé"), "cafe naive resume");
    }

    #[test]
    fn truncate_utf8_safe_never_panics_on_multibyte() {
        let s = "Şirket İletişim Özeti 🚀";
        assert_eq!(truncate_utf8_safe(s, 0), "");
        assert_eq!(truncate_utf8_safe(s, 6), "Şirket");
        assert_eq!(truncate_utf8_safe(s, 100), s);
    }

    #[test]
    fn normalize_subject_strips_multilingual_prefixes() {
        assert_eq!(
            normalize_subject_for_thread("Re: Ynt: İlt: Fwd:   Q4   Bütçe  Planı "),
            "Q4 Bütçe Planı"
        );
        assert_eq!(normalize_subject_for_thread("RE:   "), "");
    }
}
