use sei_types::sanitize::DiaryDate;

#[test]
fn diary_date_rejects_invalid_calendar_dates() {
    let leap: DiaryDate = "2024-02-29".parse().unwrap();
    assert_eq!(leap.to_string(), "2024-02-29");
    for invalid in [
        "2026-02-30",
        "2026-13-01",
        "../etc/passwd",
        "2024-2-29",
        "+024-02-29",
        "2024-02-29Z",
    ] {
        assert!(invalid.parse::<DiaryDate>().is_err());
        assert!(serde_json::from_value::<DiaryDate>(invalid.into()).is_err());
    }
}
