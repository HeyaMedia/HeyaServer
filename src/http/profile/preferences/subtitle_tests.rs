use super::super::entry::Section;
use super::*;

#[test]
fn subtitle_preferences_round_trip() {
    for (wire, key, choices) in [
        (
            "subtitleStyle",
            "subtitle_style",
            ["None", "Outline", "Box"],
        ),
        (
            "subtitleSize",
            "subtitle_size",
            ["Small", "Medium", "Large"],
        ),
    ] {
        assert_eq!(slots(wire), [key]);
        for choice in choices {
            let value = json!(choice);
            assert!(Section::Preferences.entry(wire, value.clone()).is_ok());
            let Ok(rows) = encode(wire, &value) else {
                panic!("could not store {wire} = {choice}");
            };
            assert_eq!(decode(key, &rows.into_iter().collect()), Some(value));
        }
        for invalid in [json!(false), json!("outline"), json!("Unknown")] {
            assert!(Section::Preferences.entry(wire, invalid.clone()).is_err());
            assert!(encode(wire, &invalid).is_err());
        }
    }
}
