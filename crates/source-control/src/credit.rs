//! The line a bot's write credits its driver with.

/// `body` with a `Driven by` line naming `driver_link`, the profile link of
/// the person a bot or App wrote it for; unchanged when there is none or the
/// line is already there.
pub fn credit_driver(body: &str, driver_link: Option<&str>) -> String {
    let Some(link) = driver_link else {
        return body.to_string();
    };
    let credit = format!("Driven by {link}");
    if body.contains(&credit) {
        body.to_string()
    } else if body.trim().is_empty() {
        credit
    } else {
        format!("{}\n\n{credit}", body.trim_end())
    }
}
