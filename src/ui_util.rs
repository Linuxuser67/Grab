//! Small GTK helpers shared by dialogs, toasts and status surfaces.

use adw::prelude::*;
use gettextrs::gettext;
use libadwaita as adw;

/// Construct a toast that treats its title as plain text. Dynamic content is
/// data, never Pango markup.
pub(crate) fn plain_toast(message: &str) -> adw::Toast {
    adw::Toast::builder()
        .title(message)
        .use_markup(false)
        .build()
}

/// Destructive confirm dialog: Cancel/confirm responses, destructive styling,
/// Cancel as default and close. The body runs only on explicit confirmation,
/// since dialogs sit open while the queue may change.
pub(crate) fn destructive_confirm(
    parent: &impl gtk4::glib::object::IsA<gtk4::Widget>,
    heading: &str,
    body: &str,
    confirm_label: &str,
    on_confirm: impl Fn() + 'static,
) {
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .build();
    dialog.add_response("cancel", &gettext("Cancel"));
    dialog.add_response("confirm", confirm_label);
    dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog.connect_response(None, move |_, response| {
        if response == "confirm" {
            on_confirm();
        }
    });
    dialog.present(Some(parent));
}

/// Substitute named placeholders in one pass. Inserted values are appended
/// verbatim and are never scanned again for placeholder-like text.
pub(crate) fn format_template(template: &str, values: &[(&str, &str)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut remaining = template;
    while let Some(start) = remaining.find('{') {
        output.push_str(&remaining[..start]);
        let tail = &remaining[start..];
        let replacement = values
            .iter()
            .find(|(key, _)| tail.starts_with(&format!("{{{key}}}")));
        if let Some((key, value)) = replacement {
            output.push_str(value);
            remaining = &tail[key.len() + 2..];
        } else {
            output.push('{');
            remaining = &tail[1..];
        }
    }
    output.push_str(remaining);
    output
}

#[cfg(test)]
mod tests {
    use super::format_template;

    #[test]
    fn placeholder_like_inserted_values_are_not_rescanned() {
        assert_eq!(
            format_template(
                "Could not {verb} {what}: {e}",
                &[
                    ("verb", "open"),
                    ("what", "{e}.mkv"),
                    ("e", "permission denied"),
                ],
            ),
            "Could not open {e}.mkv: permission denied"
        );
    }

    #[test]
    fn unknown_placeholders_are_preserved() {
        assert_eq!(
            format_template("Value {known} {unknown}", &[("known", "ok")]),
            "Value ok {unknown}"
        );
    }
}
