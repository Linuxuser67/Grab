use super::*;

#[test]
fn inserted_values_are_not_rescanned_as_placeholders() {
    assert_eq!(
        format_gettext_template(
            "Restored {restored}/{total}; first failure: {filename}: {error}",
            &[
                ("restored", "2"),
                ("total", "5"),
                ("filename", "video-{total}.mkv"),
                ("error", "file contains {restored}"),
            ],
        ),
        "Restored 2/5; first failure: video-{total}.mkv: file contains {restored}"
    );
}

#[test]
fn unknown_placeholders_are_preserved() {
    assert_eq!(
        format_gettext_template("Unknown {other}; value {value}", &[("value", "ok")]),
        "Unknown {other}; value ok"
    );
}
