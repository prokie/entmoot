//! Member avatars: their picture once it has loaded, or else their initial on a colour of their
//! own.

use entmoot_proto::blob::BlobHash;
use iced::Element;
use iced::widget::{Space, container, image, stack, text};

use crate::attachments::ImageSlot;
use crate::{ConnectedServerState, Message, theme};

/// The avatar of member `user_id`, called `name`, `size` pixels wide. Someone who is no longer
/// a member gets their initial.
pub(super) fn member_avatar<'a>(
    conn: &ConnectedServerState,
    user_id: &str,
    name: &str,
    size: f32,
) -> Element<'a, Message> {
    let picture = conn
        .users
        .iter()
        .find(|u| u.id == user_id)
        .and_then(|u| u.avatar_hash.as_deref())
        .and_then(|hash| BlobHash::parse(hash).ok())
        .and_then(|hash| match conn.images.get(&hash) {
            Some(ImageSlot::Ready(image)) => Some(image.first()),
            _ => None,
        });
    avatar(picture, user_id, name, size)
}

/// A round avatar `size` pixels wide: `picture`, or else the initial of `name` on a colour
/// picked from `seed`.
pub(super) fn avatar<'a>(
    picture: Option<&image::Handle>,
    seed: &str,
    name: &str,
    size: f32,
) -> Element<'a, Message> {
    if let Some(handle) = picture {
        return image(handle.clone())
            .width(size)
            .height(size)
            .border_radius(size / 2.0)
            .into();
    }
    let initial: String = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map_or_else(|| "?".to_string(), |c| c.to_uppercase().collect());
    container(text(initial).size(size * 0.45).color(theme::TEXT_PRIMARY))
        .center(size)
        .style(theme::avatar_placeholder_style(theme::avatar_color(seed)))
        .into()
}

/// `avatar` in a ring that turns green while its owner speaks.
pub(super) fn with_speaking_ring(
    avatar: Element<'_, Message>,
    speaking: bool,
) -> Element<'_, Message> {
    container(avatar)
        .padding(2)
        .style(theme::avatar_ring_style(speaking))
        .into()
}

/// `avatar`, `size` pixels wide, with a dot in its corner saying whether its owner is online.
pub(super) fn with_presence_dot(
    avatar: Element<'_, Message>,
    size: f32,
    online: bool,
) -> Element<'_, Message> {
    let dot_size = (size * 0.38).round();
    let dot = container(Space::new().width(dot_size).height(dot_size))
        .style(theme::presence_dot_style(online));
    stack![avatar, container(dot).align_right(size).align_bottom(size),].into()
}
