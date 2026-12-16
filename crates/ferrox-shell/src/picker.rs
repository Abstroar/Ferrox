//! The profile picker, shown when no profile was named, and the start-up
//! choice behind it.

pub(crate) struct ProfilePickerState {
    pub(crate) profiles: Vec<String>,
    pub(crate) new_name: String,
    pub(crate) error: Option<String>,
    pub(crate) pending_selection: Option<String>,
}

/// What startup should do, decided before any profile is loaded.
#[derive(Debug, PartialEq, Eq)]
enum StartupChoice {
    /// Open this profile, creating it if it does not exist yet.
    Open(String),
    /// Show the picker over these profiles.
    Pick(Vec<String>),
}

/// The startup decision, with no filesystem access: `requested` is `--profile`,
/// `existing` is whatever `list_profiles()` found.
fn choose_startup(requested: Option<String>, existing: Vec<String>) -> StartupChoice {
    match requested {
        Some(name) => StartupChoice::Open(name),
        None => match existing.len() {
            0 => StartupChoice::Open("default".to_string()),
            1 => StartupChoice::Open(existing[0].clone()),
            _ => StartupChoice::Pick(existing),
        },
    }
}

pub(crate) fn resolve_startup_profile(
    profile_name: Option<String>,
) -> (Option<ferrox_config::ProfileConfig>, Option<Vec<String>>) {
    let existing = ferrox_config::list_profiles().unwrap_or_default();
    match choose_startup(profile_name, existing) {
        StartupChoice::Open(name) => {
            let p = ferrox_config::load_or_create_profile(&name).unwrap_or_else(|e| {
                tracing::warn!("could not load profile '{name}': {e} — using defaults");
                ferrox_config::ProfileConfig::new(&name)
            });
            (Some(p), None)
        }
        StartupChoice::Pick(profiles) => (None, Some(profiles)),
    }
}

pub(crate) fn draw_profile_picker(ui: &mut egui::Ui, picker: &mut ProfilePickerState) {
    egui::CentralPanel::default().show_inside(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(40.0);
            ui.heading("Choose a Profile");
            ui.add_space(24.0);
            egui::Grid::new("profile_grid")
                .num_columns(3)
                .spacing([16.0, 16.0])
                .show(ui, |ui| {
                    for (i, name) in picker.profiles.iter().enumerate() {
                        if i > 0 && i % 3 == 0 {
                            ui.end_row();
                        }
                        let btn = egui::Button::new(egui::RichText::new(name).size(16.0))
                            .min_size(egui::vec2(140.0, 70.0));
                        if ui.add(btn).clicked() {
                            picker.pending_selection = Some(name.clone());
                        }
                    }
                });
            ui.add_space(32.0);
            ui.separator();
            ui.add_space(16.0);
            ui.label(egui::RichText::new("New profile").strong());
            ui.horizontal(|ui| {
                let response = ui.text_edit_singleline(&mut picker.new_name);
                let create = ui.button("Create");
                if create.clicked()
                    || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    let n = picker.new_name.trim().to_string();
                    if n.is_empty() {
                        picker.error = Some("Profile name cannot be empty.".into());
                    } else {
                        picker.error = None;
                        picker.pending_selection = Some(n);
                    }
                }
            });
            if let Some(err) = &picker.error {
                ui.colored_label(egui::Color32::RED, err);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_honours_an_explicit_profile() {
        assert_eq!(
            choose_startup(Some("work".into()), vec!["a".into(), "b".into()]),
            StartupChoice::Open("work".into()),
        );
    }

    #[test]
    fn startup_creates_default_when_there_are_no_profiles() {
        assert_eq!(
            choose_startup(None, Vec::new()),
            StartupChoice::Open("default".into())
        );
    }

    #[test]
    fn startup_opens_the_only_profile_without_asking() {
        assert_eq!(
            choose_startup(None, vec!["solo".into()]),
            StartupChoice::Open("solo".into())
        );
    }

    #[test]
    fn startup_shows_the_picker_for_several_profiles() {
        let profiles = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            choose_startup(None, profiles.clone()),
            StartupChoice::Pick(profiles)
        );
    }
}
