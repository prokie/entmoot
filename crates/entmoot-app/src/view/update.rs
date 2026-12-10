//! Update banner and the Updates card in Settings.

use entmoot_client_core::{AvailableUpdate, CURRENT_VERSION, UpdateStatus};
use iced::widget::{Column, Row, Space, button, column, container, progress_bar, row, text};
use iced::{Alignment, Element, Length};

use crate::{EntmootApp, Message, theme};

/// A small banner or card button; `primary` highlights it.
fn action<'a>(label: &'a str, message: Message, primary: bool) -> Element<'a, Message> {
    button(text(label).size(12))
        .padding([4, 10])
        .style(theme::toggle_button(false, primary))
        .on_press(message)
        .into()
}

/// `45% of 120 MB`.
fn download_progress(downloaded: u64, total: u64) -> String {
    let percent = downloaded.saturating_mul(100) / total.max(1);
    format!("{percent}% of {} MB", total.div_ceil(1_000_000))
}

fn copy_link(update: &AvailableUpdate) -> Message {
    Message::CopyReleaseLink(update.page_url.clone())
}

impl EntmootApp {
    /// Whether restarting now would drop a voice call.
    fn in_voice_call(&self) -> bool {
        self.voice_server()
            .is_some_and(|conn| conn.active_voice_channel.is_some())
    }

    /// Banner offering, downloading or finishing an update, unless there is nothing to say or
    /// the user put it off.
    pub(crate) fn view_update_banner(&self) -> Option<Element<'_, Message>> {
        let dismissed = self.update_banner_dismissed;
        let mut actions = Row::new().spacing(8).align_y(Alignment::Center);
        let mut progress = None;
        let message = match &self.update_status {
            UpdateStatus::Available(update) if !dismissed => {
                actions = actions.push(if update.installable {
                    action("Update", Message::InstallUpdate, true)
                } else {
                    action("Copy Release Link", copy_link(update), true)
                });
                actions = actions.push(action("Later", Message::DismissUpdateBanner, false));
                format!("Entmoot {} is available.", update.version)
            }
            UpdateStatus::Downloading {
                update,
                downloaded,
                total,
            } => {
                progress = Some(*downloaded as f32 / (*total).max(1) as f32);
                format!(
                    "Downloading Entmoot {}… {}",
                    update.version,
                    download_progress(*downloaded, *total)
                )
            }
            UpdateStatus::Installing(update) => format!("Installing Entmoot {}…", update.version),
            UpdateStatus::Ready(update) if !dismissed => {
                actions = actions
                    .push(action("Restart Now", Message::RestartToUpdate, true))
                    .push(action("Later", Message::DismissUpdateBanner, false));
                let call = if self.in_voice_call() {
                    " Restarting leaves your voice call."
                } else {
                    ""
                };
                format!(
                    "Entmoot {} is installed. Restart to use it.{call}",
                    update.version
                )
            }
            UpdateStatus::Failed {
                error,
                update: Some(update),
            } if !dismissed => {
                actions = actions
                    .push(action("Try Again", Message::InstallUpdate, true))
                    .push(action("Copy Release Link", copy_link(update), false))
                    .push(action("Dismiss", Message::DismissUpdateBanner, false));
                error.clone()
            }
            _ => return None,
        };

        let mut col = Column::new().spacing(8).push(
            row![
                text(message).size(13).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                actions,
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        );
        if let Some(fraction) = progress {
            col = col.push(progress_bar(0.0..=1.0, fraction).girth(6));
        }
        Some(
            container(col)
                .padding([10, 14])
                .width(Length::Fill)
                .style(theme::card_style)
                .into(),
        )
    }

    /// The Updates card in Settings: the running version, what the last check found, and the
    /// automatic check switch.
    pub(super) fn view_update_settings(&self) -> Element<'_, Message> {
        let busy = matches!(
            self.update_status,
            UpdateStatus::Checking
                | UpdateStatus::Downloading { .. }
                | UpdateStatus::Installing(_)
                | UpdateStatus::Ready(_)
        );
        let status = match &self.update_status {
            UpdateStatus::Unknown => "Not checked yet.".to_string(),
            UpdateStatus::Checking => "Checking for updates…".to_string(),
            UpdateStatus::UpToDate => "This is the latest version.".to_string(),
            UpdateStatus::Available(update) if update.installable => {
                format!("Entmoot {} is available.", update.version)
            }
            UpdateStatus::Available(update) => format!(
                "Entmoot {} is available. This build can't update itself; download it from the \
                 release page.",
                update.version
            ),
            UpdateStatus::Downloading {
                update,
                downloaded,
                total,
            } => format!(
                "Downloading Entmoot {}… {}",
                update.version,
                download_progress(*downloaded, *total)
            ),
            UpdateStatus::Installing(update) => format!("Installing Entmoot {}…", update.version),
            UpdateStatus::Ready(update) => {
                format!(
                    "Entmoot {} is installed. Restart to use it.",
                    update.version
                )
            }
            UpdateStatus::Failed { error, .. } => error.clone(),
        };

        let mut actions = Row::new().spacing(8).align_y(Alignment::Center);
        match &self.update_status {
            UpdateStatus::Available(update) if update.installable => {
                actions = actions.push(action("Update", Message::InstallUpdate, true));
            }
            UpdateStatus::Available(update) => {
                actions = actions.push(action("Copy Release Link", copy_link(update), true));
            }
            UpdateStatus::Ready(_) => {
                actions = actions.push(action("Restart Now", Message::RestartToUpdate, true));
            }
            UpdateStatus::Failed {
                update: Some(update),
                ..
            } => {
                actions = actions
                    .push(action("Try Again", Message::InstallUpdate, true))
                    .push(action("Copy Release Link", copy_link(update), false));
            }
            _ => {}
        }

        let mut col = column![
            row![
                text("Updates").size(16).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                button(text("Check Now").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press_maybe((!busy).then_some(Message::CheckForUpdates)),
            ]
            .align_y(Alignment::Center),
            text(format!("Entmoot {CURRENT_VERSION}. {status}"))
                .size(12)
                .color(theme::TEXT_MUTED),
        ]
        .spacing(10);
        if let UpdateStatus::Downloading {
            downloaded, total, ..
        } = self.update_status
        {
            col =
                col.push(progress_bar(0.0..=1.0, downloaded as f32 / total.max(1) as f32).girth(6));
        }
        col = col.push(actions).push(
            row![
                button(text("Check Automatically").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, self.check_for_updates))
                    .on_press(Message::ToggleCheckForUpdates),
                text("Looks for a new release on GitHub at startup and every 12 hours.")
                    .size(12)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );

        container(col)
            .padding(18)
            .width(Length::Fill)
            .style(theme::card_style)
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_progress_reads_well() {
        assert_eq!(download_progress(0, 120_000_000), "0% of 120 MB");
        assert_eq!(download_progress(54_000_000, 120_000_000), "45% of 120 MB");
        assert_eq!(download_progress(0, 0), "0% of 0 MB");
    }
}
