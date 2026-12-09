//! Image attachments shown large, over the dimmed window.

use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::AttachmentInfo;
use iced::widget::{Space, button, column, container, image, row, text};
use iced::{Alignment, ContentFit, Element, Length};

use super::chat::save_status;
use crate::attachments::{ImageSlot, SaveState, format_size, inline_image};
use crate::{ConnectedServerState, EntmootApp, Message, theme};

impl EntmootApp {
    /// The viewer's full image (playing it if animated), its thumbnail while it loads, with
    /// its name and size and buttons saving it and closing the viewer.
    pub(super) fn view_image_viewer<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        attachment: &'a AttachmentInfo,
    ) -> Element<'a, Message> {
        let full = BlobHash::parse(&attachment.blob_hash)
            .ok()
            .and_then(|hash| conn.images.get(&hash));
        let thumb = inline_image(attachment).and_then(|(hash, _, _)| conn.images.get(&hash));
        let (handle, status) = match (full, thumb) {
            (Some(ImageSlot::Ready(full)), _) => (Some(full.frame_at(conn.animation_now)), None),
            (Some(ImageSlot::Failed), Some(ImageSlot::Ready(thumb))) => (
                Some(thumb.frame_at(conn.animation_now)),
                Some("Could not load the full image"),
            ),
            (Some(ImageSlot::Failed), _) => (None, Some("Could not load the image")),
            (_, Some(ImageSlot::Ready(thumb))) => (
                Some(thumb.frame_at(conn.animation_now)),
                Some("Loading the full image…"),
            ),
            _ => (None, Some("Loading…")),
        };

        let size = match (attachment.width, attachment.height) {
            (Some(width), Some(height)) => {
                format!("{width}×{height} · {}", format_size(attachment.size_bytes))
            }
            _ => format_size(attachment.size_bytes),
        };
        let mut bar = row![
            column![
                text(&attachment.filename)
                    .size(14)
                    .color(theme::TEXT_PRIMARY),
                text(size).size(11).color(theme::TEXT_MUTED),
            ]
            .spacing(2),
            Space::new().width(Length::Fill),
        ]
        .spacing(10)
        .align_y(Alignment::Center);
        if let Some(status) = status {
            bar = bar.push(text(status).size(12).color(theme::TEXT_MUTED));
        }
        let save_state = conn.saves.get(&attachment.id);
        if let Some((status, color)) = save_status(save_state, attachment.size_bytes) {
            bar = bar.push(text(status).size(12).color(color));
        }
        let mut save_btn = button(text("Save").size(12))
            .padding([5, 12])
            .style(theme::toggle_button(false, false));
        if !matches!(save_state, Some(SaveState::Saving { .. })) {
            save_btn = save_btn.on_press(Message::SaveAttachment(Box::new(attachment.clone())));
        }
        bar = bar.push(save_btn).push(
            button(text("Close").size(12))
                .padding([5, 12])
                .style(theme::toggle_button(false, false))
                .on_press(Message::CloseImageViewer),
        );

        let body: Element<'a, Message> = match handle {
            Some(handle) => image(handle.clone())
                .content_fit(ContentFit::ScaleDown)
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
            None => Space::new().width(Length::Fill).height(Length::Fill).into(),
        };
        container(column![bar, body].spacing(12))
            .padding(14)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::image_viewer_style)
            .into()
    }
}
