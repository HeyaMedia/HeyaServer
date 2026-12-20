//! Canonical spellings for requests and stored locale keys. Keep the
//! upstream request space finite even when many clients share a worker.
//! The first region for a language is the default for a bare language code.
pub const LOCALES: &[&str] = &[
    "en-US", "en-GB", "en-AU", "en-CA", "en-NZ", "en-IN", "da-DK", "de-DE", "de-AT", "de-CH",
    "es-ES", "es-MX", "es-AR", "es-CL", "es-CO", "es-PE", "fr-FR", "fr-CA", "fr-BE", "fr-CH",
    "it-IT", "nl-NL", "nl-BE", "pt-BR", "pt-PT", "ja-JP", "ko-KR", "zh-CN", "zh-TW", "zh-HK",
    "zh-SG", "ar-SA", "ar-AE", "ar-EG", "ar-MA", "bn-BD", "bn-IN", "ms-MY", "ms-SG", "ab-AB",
    "af-ZA", "am-AM", "as-AS", "av-AV", "az-AZ", "ba-BA", "be-BY", "bg-BG", "bo-BO", "bs-BS",
    "ca-ES", "ce-CE", "cs-CZ", "cv-CV", "cy-GB", "dv-DV", "ee-EE", "el-GR", "eo-EO", "et-EE",
    "eu-ES", "fa-IR", "fi-FI", "fj-FJ", "fo-FO", "fy-FY", "ga-IE", "gl-ES", "gu-IN", "gu-GU",
    "gv-GV", "ha-NG", "ha-HA", "he-IL", "hi-IN", "hr-HR", "ht-HT", "hu-HU", "hy-AM", "ia-IA",
    "id-ID", "ig-IG", "is-IS", "jv-JV", "ka-GE", "kk-KZ", "km-KH", "km-KM", "kn-IN", "ks-KS",
    "ku-TR", "kw-KW", "ky-KG", "la-LA", "lb-LB", "li-LI", "lo-LA", "lo-LO", "lt-LT", "lv-LV",
    "mg-MG", "mi-MI", "mk-MK", "ml-IN", "mn-MN", "mr-IN", "my-MM", "my-MY", "nb-NO", "ne-NP",
    "nn-NO", "nn-NN", "no-NO", "nv-NV", "oc-FR", "om-OM", "or-OR", "os-OS", "pa-IN", "pi-PI",
    "pl-PL", "ps-PS", "qu-QU", "ro-RO", "ru-RU", "sa-SA", "sc-SC", "sd-SD", "se-SE", "sh-SH",
    "si-LK", "sk-SK", "sl-SI", "so-SO", "sq-AL", "sr-RS", "sv-SE", "sw-TZ", "ta-IN", "te-IN",
    "tg-TG", "th-TH", "tk-TK", "tl-PH", "tr-TR", "tt-TT", "tw-TW", "ug-UG", "uk-UA", "ur-PK",
    "uz-UZ", "vi-VN", "vo-VO", "wa-WA", "yi-YI", "za-ZA", "zu-ZA", "fil-PH", "yue-HK",
];

pub fn locale(value: Option<&str>) -> Option<&'static str> {
    let value = value.unwrap_or("en-US");
    if !(2..=6).contains(&value.len()) {
        return None;
    }
    LOCALES.iter().copied().find(|code| {
        code.eq_ignore_ascii_case(value)
            || code
                .split_once('-')
                .is_some_and(|(base, _)| base.eq_ignore_ascii_case(value))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_request_languages() {
        assert_eq!(locale(None), Some("en-US"));
        assert_eq!(locale(Some("da")), Some("da-DK"));
        assert_eq!(locale(Some("FR-ca")), Some("fr-CA"));
        assert_eq!(locale(Some("pt")), Some("pt-BR"));
        for invalid in ["", "und", "zz-ZZ", "en/US", "fr_FR", "en-US ", "en-GB,en"] {
            assert_eq!(locale(Some(invalid)), None);
        }
        let unique = LOCALES.iter().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(unique.len(), LOCALES.len());
    }
}
